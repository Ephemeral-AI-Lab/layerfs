use crate::support::fixture as payload_support;
use layerfs_overlay::*;
use payload_support::*;
use std::sync::Arc;
pub(crate) fn maintain(db: &Overlay) {
    let mut cursor = MaintenanceCursor::default();
    for _ in 0..2000 {
        let Some(step) = db.maintain(cursor).unwrap() else {
            return;
        };
        assert!(step.work.rows <= 64 && step.work.data_bytes <= 65536);
        cursor = step.cursor;
    }
    panic!("maintenance deadline");
}
fn bytes(db: &Overlay, read: FileRead, base: &[u8]) -> Vec<u8> {
    let plan = db.read_file(read, 0, READ_WINDOW as u32).unwrap().unwrap();
    let mut data = plan.data;
    for (slot, byte) in data.iter_mut().enumerate() {
        if plan
            .inherited
            .get(slot / 8)
            .is_some_and(|b| b & (1 << (slot % 8)) != 0)
        {
            *byte = base.get(slot).copied().unwrap_or(0)
        }
    }
    data
}
#[test]
fn independent_orphan_survives_many_installs_and_failures_and_last_read_owner() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([112; 32]).unwrap();
    let mut source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, i64::MAX as u64, pattern(8199, 3));
    file.write(4000, b"before unlink");
    let open = db
        .open_file(source, 1, &file.inode(file.expect.len() as u64), true)
        .unwrap();
    assert_eq!(db.retained_file(1).unwrap(), Some(open));
    assert!(db.open_file(source, 1, &file.inode(8199), true).is_err());
    let mut removed = file.inode(file.expect.len() as u64);
    removed.nlink = 0;
    let p = db
        .apply(
            source,
            &Changes {
                inodes: vec![removed],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(p).unwrap();
    let mut expect = file.expect.clone();
    for round in 0..20 {
        let read = db.acquire_file_read(source, open, 100 + round).unwrap();
        assert_eq!(bytes(&db, read, &file.base), expect);
        assert_eq!(db.retained_file_read(100 + round).unwrap(), Some(read));
        db.release_file_read(read).unwrap();
        assert!(db.read_file(read, 0, 1).is_err());
        let mut inode = db.source_inode(source, i64::MAX as u64).unwrap().unwrap();
        let tail = format!("round{round:02}").into_bytes();
        let offset = inode.size;
        inode.size += tail.len() as u64;
        let p = db
            .apply(
                source,
                &Changes {
                    open: Some(open),
                    inodes: vec![inode],
                    write: Some(PayloadWrite {
                        serial: i64::MAX as u64,
                        offset,
                        data: Arc::from(tail.clone()),
                    }),
                    ..Changes::default()
                },
            )
            .unwrap();
        db.reply_attempted(p).unwrap();
        expect.extend(tail);
        db.release_base_source(source).unwrap();
        let capture = db.capture().unwrap();
        if round % 2 == 1 {
            db.install(capture, [round as u8; 32]).unwrap();
        } else {
            db.resolve_failed_capture(capture).unwrap();
        }
        maintain(&db);
        assert!(db.capture_ready().unwrap());
        source = db.acquire_base_source(round + 2).unwrap();
    }
    let read = db.acquire_file_read(source, open, 999).unwrap();
    db.close_file(open).unwrap();
    assert!(db.check_file(open, false).is_err());
    maintain(&db);
    assert_eq!(bytes(&db, read, &file.base), expect);
    db.close().unwrap();
    db.release_base_source(source).unwrap();
    assert_eq!(db.cleanup_state().unwrap(), CleanupState::Held);
    assert_eq!(bytes(&db, read, &file.base), expect);
    db.release_file_read(read).unwrap();
    maintain(&db);
    assert_eq!(db.cleanup_state().unwrap(), CleanupState::Queued);
    db.close_database().unwrap();
}
#[test]
fn captured_reader_preserves_sealed_bytes_across_install_and_blocks_failed_fold() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([114; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut f = File::new(&db, source, 9, Vec::new());
    f.write(0, b"sealed");
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    assert_eq!(db.retained_captured_reader(1).unwrap(), Some(reader));
    let sealed_rows = db.reader_inodes(reader, 0).unwrap();
    let sealed_names = db.reader_directory_entries(reader, None).unwrap();
    db.install(capture, [115; 32]).unwrap();
    maintain(&db);
    assert_eq!(db.reader_inodes(reader, 0).unwrap(), sealed_rows);
    assert_eq!(
        db.reader_directory_entries(reader, None).unwrap(),
        sealed_names
    );
    assert_eq!(
        db.read_captured(reader, 9, 0, 32).unwrap().unwrap().data,
        b"sealed"
    );
    db.release_captured_reader(reader).unwrap();
    assert!(db.read_captured(reader, 9, 0, 32).is_err());
    maintain(&db);
    let source = db.acquire_base_source(2).unwrap();
    f.source = source;
    f.write(0, b"second");
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 2).unwrap();
    db.resolve_failed_capture(capture).unwrap();
    maintain(&db);
    assert!(!db.capture_ready().unwrap());
    assert_eq!(
        db.read_captured(reader, 9, 0, 32).unwrap().unwrap().data,
        b"second"
    );
    db.release_captured_reader(reader).unwrap();
    maintain(&db);
    assert!(db.capture_ready().unwrap());
}

#[test]
fn operation_custody_never_reuses_an_exposed_owner() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([122; 32]).unwrap();
    let first = db.acquire_operation(1).unwrap();
    assert_eq!(db.retained_operation(1).unwrap(), Some(first));
    assert!(db.acquire_operation(1).is_err());
    db.release_operation(first).unwrap();
    let second = db.acquire_operation(1).unwrap();
    assert_ne!(first, second);
    assert!(db.release_operation(first).is_err());
    maintain(&db);
    db.close().unwrap();
    assert_eq!(db.cleanup_state().unwrap(), CleanupState::Held);
    db.release_operation(second).unwrap();
    maintain(&db);
    assert_eq!(db.cleanup_state().unwrap(), CleanupState::Queued);
    db.close_database().unwrap();
}

#[test]
fn unowned_unlinked_payload_is_reclaimed_live_but_its_namespace_tombstone_remains() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([126; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut f = File::new(&db, source, 4, Vec::new());
    f.write(0, &pattern(131072, 3));
    let allocated = db.pages().unwrap();
    let mut inode = f.inode(131072);
    inode.nlink = 0;
    let p = db
        .apply(
            source,
            &Changes {
                inodes: vec![inode],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(p).unwrap();
    maintain(&db);
    assert!(db.source_read(source, 4, 0, 1).is_err());
    assert_eq!(db.inode(4).unwrap().unwrap().nlink, 0);
    assert!(db.pages().unwrap().1 > allocated.1);
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    db.resolve_failed_capture(capture).unwrap();
    maintain(&db);
    assert_eq!(db.inode(4).unwrap().unwrap().nlink, 0);
    let source = db.acquire_base_source(2).unwrap();
    assert!(db.source_read(source, 4, 0, 1).is_err());
}

#[test]
fn custody_and_orphan_jobs_keep_point_work_beside_unrelated_owners() {
    let mut reference = None;
    for scale in [128, 1024, 4096] {
        // Closed fixture per scale: only the unrelated owner population varies.
        // Prior files would add a range-end index neighbor to the read program.
        let temp = Temp::new();
        let db = temp.db();
        db.open_workspace([132; 32]).unwrap();
        let source = db.acquire_base_source(1).unwrap();
        for owner in 0..scale {
            db.acquire_operation(owner + 10000).unwrap();
        }
        let serial = 17;
        let mut f = File::new(&db, source, serial, Vec::new());
        f.write(0, &pattern(8199, 3));
        let mut open = None;
        let a = work(&db, || {
            open = Some(db.open_file(source, scale, &f.inode(8199), true).unwrap());
        });
        let open = open.unwrap();
        let mut inode = f.inode(8199);
        inode.nlink = 0;
        let b = work(&db, || {
            let p = db
                .apply(
                    source,
                    &Changes {
                        inodes: vec![inode.clone()],
                        ..Changes::default()
                    },
                )
                .unwrap();
            db.reply_attempted(p).unwrap();
        });
        let mut read = None;
        let c = work(&db, || {
            read = Some(db.acquire_file_read(source, open, scale).unwrap());
        });
        let read = read.unwrap();
        let d = work(&db, || {
            assert_eq!(bytes(&db, read, &[]), f.expect);
        });
        inode.size += 4;
        let e = work(&db, || {
            let p = db
                .apply(
                    source,
                    &Changes {
                        open: Some(open),
                        inodes: vec![inode],
                        write: Some(PayloadWrite {
                            serial,
                            offset: 8199,
                            data: Arc::from(&b"tail"[..]),
                        }),
                        ..Changes::default()
                    },
                )
                .unwrap();
            db.reply_attempted(p).unwrap();
        });
        let row = [a, b, c, d, e];
        println!("S6_CUSTODY_PROFILE unrelated={scale} open={a:?} unlink={b:?} acquire_read={c:?} read={d:?} descriptor_append={e:?} fullscan=0 sorts=0 autoindex=0 reprepare=0");
        if let Some(expected) = reference {
            assert_eq!(row, expected)
        } else {
            reference = Some(row)
        }
        db.close_file(open).unwrap();
        db.release_file_read(read).unwrap();
        maintain(&db);
    }
}

#[test]
fn logical_close_refuses_new_captured_owners_and_keeps_existing_consumers() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([136; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut f = File::new(&db, source, 4, Vec::new());
    f.write(0, b"sealed before close");
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    db.close().unwrap();
    assert!(matches!(
        db.acquire_captured_reader(capture, 2),
        Err(OverlayError::Closed)
    ));
    assert_eq!(
        db.read_captured(reader, 4, 0, 64).unwrap().unwrap().data,
        b"sealed before close"
    );
    db.release_closed_capture(capture).unwrap();
    assert_eq!(db.cleanup_state().unwrap(), CleanupState::Held);
    db.release_captured_reader(reader).unwrap();
    assert_eq!(db.cleanup_state().unwrap(), CleanupState::Queued);
    db.close_database().unwrap();
}

#[test]
fn three_layer_orphan_composition_preserves_cutoffs_and_an_independent_pre_unlink_reader() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([142; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut f = File::new(&db, source, 7, pattern(8199, 3));
    f.write(4000, b"sealed crossing");
    let sealed = f.expect.clone();
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let source = db.acquire_base_source(2).unwrap();
    f.source = source;
    f.resize(5000);
    f.resize(9000);
    f.write(8199, b"new tail");
    let open = db.open_file(source, 1, &f.inode(9000), true).unwrap();
    let mut inode = f.inode(9000);
    inode.nlink = 0;
    let p = db
        .apply(
            source,
            &Changes {
                inodes: vec![inode],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(p).unwrap();
    let read = db.acquire_file_read(source, open, 1).unwrap();
    assert_eq!(bytes(&db, read, &f.base), f.expect);
    db.resolve_failed_capture(capture).unwrap();
    let mut cursor = MaintenanceCursor::default();
    for _ in 0..1000 {
        assert_eq!(bytes(&db, read, &f.base), f.expect);
        let Some(step) = db.maintain(cursor).unwrap() else {
            break;
        };
        cursor = step.cursor;
    }
    assert!(!db.capture_ready().unwrap());
    let p = db.read_captured(reader, 7, 0, 131072).unwrap().unwrap();
    let mut got = p.data;
    for (slot, byte) in got.iter_mut().enumerate() {
        if p.inherited
            .get(slot / 8)
            .is_some_and(|b| b & (1 << (slot % 8)) != 0)
        {
            *byte = f.base[slot]
        }
    }
    assert_eq!(got, sealed);
    db.release_captured_reader(reader).unwrap();
    maintain(&db);
    assert!(db.capture_ready().unwrap());
    assert_eq!(bytes(&db, read, &f.base), f.expect);
    db.close_file(open).unwrap();
    db.release_file_read(read).unwrap();
    maintain(&db);
    assert_eq!(db.inode(7).unwrap().unwrap().nlink, 0);
}

#[test]
fn a_last_release_under_a_generation_hold_parks_the_layer_for_the_queue() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([152; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut f = File::new(&db, source, 7, Vec::new());
    f.write(0, &pattern(8199, 3));
    let sealed = f.expect.clone();
    db.release_base_source(source).unwrap();
    // The capture and its reader hold the generation the file was written in.
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let source = db.acquire_base_source(2).unwrap();
    f.source = source;
    let open = db.open_file(source, 1, &f.inode(8199), true).unwrap();
    let mut inode = f.inode(8199);
    inode.nlink = 0;
    let p = db
        .apply(
            source,
            &Changes {
                inodes: vec![inode],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(p).unwrap();
    let counts = || db.resources().unwrap().counts;
    let (cells, queued) = (counts().payload_cells, counts().maintenance_targets);
    // Two whole cells in one row and the tail in another.
    assert_eq!(
        (db.resources().unwrap().open.orphan_files, cells, queued),
        (1, 2, 1)
    );

    // The last reference leaves with no owner step in between. Its job
    // releases both lower layers and deletes the orphan and its queued
    // item; the held layer keeps its cells and is parked, not ready.
    db.close_file(open).unwrap();
    let after = counts();
    assert_eq!(
        (
            db.resources().unwrap().open.orphan_files,
            after.payload_cells,
            after.maintenance_targets,
            after.ready_targets
        ),
        (0, 2, 1, 0)
    );
    assert_eq!(db.maintain(MaintenanceCursor::default()).unwrap(), None);
    assert!(!db.maintenance_pending());
    let p = db.read_captured(reader, 7, 0, 131072).unwrap().unwrap();
    assert_eq!(p.data, sealed);

    // The generation's release wakes the parked retirement and the queue
    // finishes it.
    db.resolve_failed_capture(capture).unwrap();
    db.release_captured_reader(reader).unwrap();
    maintain(&db);
    let end = counts();
    assert_eq!((end.payload_cells, end.maintenance_targets), (0, 0));
    assert!(db.capture_ready().unwrap());
    assert_eq!(db.inode(7).unwrap().unwrap().nlink, 0);
}

#[test]
fn inode_reads_probe_the_orphan_domain_only_while_an_orphan_exists() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([142; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    // One inode observation and the Inode-family statements it attempted,
    // when no copy of the row is kept from the job before it.
    let read = |source: BaseSource, serial: u64| {
        forget_rows(&db);
        let before = db.diagnostics();
        let inode = db.source_inode(source, serial).unwrap();
        let work = db.diagnostics().since(&before);
        (
            inode,
            work.statements[StatementKind::Inode as usize].attempts,
        )
    };
    let unlink = |file: &File<'_>| {
        let mut removed = file.inode(file.expect.len() as u64);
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
    };
    let mut kept = File::new(&db, source, 7, Vec::new());
    kept.write(0, b"kept");
    let mut unowned = File::new(&db, source, 8, Vec::new());
    unowned.write(0, b"gone");

    // No orphan has been created by this engine: one seek per inode, and none
    // for one this Workspace never changed.
    assert_eq!(read(source, 7).1, 1);
    assert_eq!(read(source, 9), (None, 0));
    // An unlink with no owner creates none either: its row is a tombstone.
    unlink(&unowned);
    let (tombstone, attempts) = read(source, 8);
    assert_eq!((tombstone.unwrap().nlink, attempts), (0, 1));
    assert_eq!(read(source, 7).1, 1);

    // The last unlink of an open file creates the first orphan.
    let open = db.open_file(source, 1, &kept.inode(4), true).unwrap();
    unlink(&kept);
    // Its orphan-domain row is found by the probe, which answers alone.
    let (orphan, attempts) = read(source, 7);
    let orphan = orphan.expect("the orphan keeps its metadata");
    assert_eq!((orphan.nlink, orphan.size, attempts), (0, 4, 1));
    // While it exists, a read of any other serial asks the orphan map in
    // memory and costs the seek alone (#359 F-B2).
    assert_eq!(read(source, 9), (None, 0));
    assert_eq!(read(source, 8).1, 1);

    // A descriptor write lands in the orphan domain and is read back from it.
    let publication = db
        .apply(
            source,
            &Changes {
                open: Some(open),
                inodes: vec![Inode { size: 6, ..orphan }],
                write: Some(PayloadWrite {
                    serial: 7,
                    offset: 4,
                    data: Arc::from(b"+2".as_slice()),
                }),
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(publication).unwrap();
    let (orphan, attempts) = read(source, 7);
    assert_eq!((orphan.unwrap().size, attempts), (6, 1));
    let window = db.acquire_file_read(source, open, 50).unwrap();
    assert_eq!(bytes(&db, window, &[]), b"kept+2");
    db.release_file_read(window).unwrap();

    // A second orphan keeps the probe on when the first is reclaimed after
    // its last owner; other serials still cost the seek alone.
    let mut also = File::new(&db, source, 10, Vec::new());
    also.write(0, b"also");
    let held = db.open_file(source, 2, &also.inode(4), true).unwrap();
    unlink(&also);
    db.close_file(open).unwrap();
    maintain(&db);
    assert_eq!(db.resources().unwrap().open.orphan_files, 1);
    assert_eq!(read(source, 10).1, 1);
    assert_eq!(read(source, 9), (None, 0));
    // The engine's last orphan is reclaimed: the probe stops in every
    // namespace, one seek per inode.
    db.close_file(held).unwrap();
    maintain(&db);
    assert_eq!(db.resources().unwrap().open.orphan_files, 0);
    assert_eq!(read(source, 7).1, 1);
    assert_eq!(read(source, 9), (None, 0));
}

#[test]
fn a_closed_workspace_keeps_its_last_orphan_for_file_disposal() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([146; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    // More cells than the one page its last owner's release drops itself:
    // rows of eight and six cells are exactly that page, and one more row.
    const SIZE: u64 = 15 * 4096;
    let mut file = File::new(&db, source, 7, Vec::new());
    file.write(0, &pattern(14 * 4096, 3));
    file.write(14 * 4096, &pattern(4096, 4));
    let open = db.open_file(source, 1, &file.inode(SIZE), true).unwrap();
    let mut removed = file.inode(SIZE);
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

    // The Workspace closes and its last owner leaves with no live
    // maintenance turn in between. The release drops one page and leaves
    // the orphan: terminal reclamation deletes the orphan row, after the
    // namespace's inode rows.
    db.close().unwrap();
    db.release_base_source(source).unwrap();
    db.close_file(open).unwrap();
    assert_eq!(db.resources().unwrap().open.orphan_files, 1);
    assert_eq!(db.cleanup_state().unwrap(), CleanupState::Queued);
    db.close_database().unwrap();
}

pub(crate) fn full(result: OverlayResult<()>) -> bool {
    match result {
        Ok(()) => false,
        Err(OverlayError::Sql(rusqlite::Error::SqliteFailure(code, _)))
            if code.code == rusqlite::ErrorCode::DiskFull =>
        {
            true
        }
        Err(error) => panic!("original database failure: {error:?}"),
    }
}
pub(crate) fn plain(serial: u64, size: u64, nlink: u64) -> Inode {
    Inode {
        serial,
        kind: InodeKind::File,
        mode: 0o644,
        mtime_seconds: 1,
        mtime_nanoseconds: 2,
        nlink,
        size,
        inherited_cutoff: 0,
        born: 0,
        entries: 0,
        subdirs: 0,
    }
}
/// One compound job of one inode row and at most one write, its reply attempted.
pub(crate) fn put(
    db: &Overlay,
    source: BaseSource,
    inode: Inode,
    write: Option<(u64, Vec<u8>)>,
) -> OverlayResult<()> {
    let write = write.map(|(offset, data)| PayloadWrite {
        serial: inode.serial,
        offset,
        data: Arc::from(data),
    });
    let publication = db.apply(
        source,
        &Changes {
            inodes: vec![inode],
            write,
            ..Changes::default()
        },
    )?;
    db.reply_attempted(publication)
}

/// The releasing job's only growth is the queue row of a layer it parks, so
/// its failure is staged with the file's real page quota and no hook: the
/// queue's last leaves are filled by the same kind of row until one more
/// needs a page the quota does not have.
#[test]
fn a_failed_release_keeps_exact_custody_until_terminal_file_disposal() {
    const ORPHAN: u64 = 1 << 20;
    const SIZE: u64 = 8199;
    let temp = Temp::new();
    let db = Overlay::create(
        &temp.0.join("overlay.sqlite"),
        ProfileConfig {
            max_pages: Some(1024),
            ..ProfileConfig::default()
        },
    )
    .unwrap();
    db.open_workspace([154; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, ORPHAN, Vec::new());
    file.write(0, &pattern(SIZE as usize, 3));
    // Files removed with no owner in the generation the capture seals: their
    // queue rows separate the orphan's own queue row from the last leaves.
    for serial in 1000..2000 {
        put(&db, source, plain(serial, 0, 1), None).unwrap();
        put(&db, source, plain(serial, 0, 0), None).unwrap();
    }
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let source = db.acquire_base_source(2).unwrap();
    file.source = source;
    let open = db.open_file(source, 1, &file.inode(SIZE), true).unwrap();
    put(&db, source, plain(ORPHAN, SIZE, 0), None).unwrap();
    for serial in 2000..4000 {
        put(&db, source, plain(serial, 0, 1), None).unwrap();
    }
    // Removals in the active generation, before the quota is near: their
    // queue rows fill the leaves beside the row the release will park, in
    // each index of the queue, whichever of them later needs a page.
    for serial in 2000..2800 {
        put(&db, source, plain(serial, 0, 0), None).unwrap();
    }

    // The quota is reached by payload, then by rows that need a page only
    // when a leaf splits, then by removals: each adds one queue row after
    // every earlier one and changes no other row's size.
    let cell = |at: u64| (at * 32768, pattern(32768, 7));
    let filled = (0..4096)
        .find(|at| {
            full(put(
                &db,
                source,
                plain(5, (at + 1) * 32768, 1),
                Some(cell(*at)),
            ))
        })
        .expect("the page quota is reached by payload");
    let rows = (0..65536)
        .find(|at| full(put(&db, source, plain(10_000 + at, 0, 1), None)))
        .expect("the page quota is reached by rows");
    let removed = (2800..4000)
        .find(|serial| full(put(&db, source, plain(*serial, 0, 0), None)))
        .expect("the page quota is reached by a queue row");

    // Inode-family statements of one read of a serial that is no orphan: the
    // seek of its row alone, also while an orphan exists (#359 F-B2).
    let probes = |db: &Overlay| {
        let before = db.diagnostics();
        assert_eq!(db.source_inode(source, 1000).unwrap().unwrap().nlink, 0);
        db.diagnostics().since(&before).statements[StatementKind::Inode as usize].attempts
    };
    let view = |db: &Overlay| {
        let read = db.acquire_file_read(source, open, 77).unwrap();
        let data = bytes(db, read, &[]);
        db.release_file_read(read).unwrap();
        data
    };
    let observed = |db: &Overlay| {
        let all = db.resources().unwrap();
        (
            all.counts,
            all.database_pages,
            all.free_pages,
            db.state().unwrap(),
            all.open,
        )
    };
    assert_eq!(probes(&db), 1);
    assert!(view(&db) == file.expect);
    let before = observed(&db);
    assert_eq!(
        (db.resources().unwrap().open.orphan_files, before.2),
        (1, 0)
    );
    let pending = db.maintenance_pending();

    // The last reference leaves. Its job deletes the engine's only orphan,
    // then fails on the queue row of the layer the capture holds.
    let sql = db.diagnostics();
    assert!(full(db.close_file(open)));
    let work = db.diagnostics().since(&sql);
    // SQLITE_FULL can roll SQLite back itself; exact custody and restored
    // state below establish the result without requiring a ROLLBACK statement.
    // Every row is as it was: the descriptor, the orphan and its bytes, the
    // queue. The orphan-domain probe is on again: without it the next
    // release would not find the orphan and would leave its rows.
    assert_eq!(observed(&db), before);
    assert_eq!(db.maintenance_pending(), pending);
    db.check_file(open, true).unwrap();
    assert_eq!(db.retained_file(1).unwrap(), Some(open));
    assert_eq!(probes(&db), 1);
    assert!(view(&db) == file.expect);
    let sealed = db
        .read_captured(reader, ORPHAN, 0, 131072)
        .unwrap()
        .unwrap();
    assert_eq!(sealed.data, file.expect);

    assert_eq!(view(&db), file.expect);
    db.close().unwrap();
    assert!(
        db.check_file(open, false).is_ok(),
        "failed release keeps its exact descriptor"
    );
    println!(
        "R7_RELEASE_ROLLBACK payload_writes={filled} rows={rows} removals={} failed={work:?} terminal_row_sweep=false replay=false",
        removed - 2000,
    );
    // The caller fences these local consumers before checked file disposal;
    // no failed release is retried or replayed.
    db.close_database().unwrap();
}

pub(crate) fn kernel_lookup_file(db: &Overlay, mount: KernelMount, serial: u64, size: u64) {
    let obs = db.observe_kernel_visit(mount, 1, None, Some(b"f"), |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(plain(serial, size, 1)),
            value: (),
        })
    });
    assert!(obs.result.is_ok());
}

pub(crate) fn unlink_with_lookup(db: &Overlay, source: BaseSource, serial: u64, size: u64) {
    let p = db
        .apply(
            source,
            &Changes {
                inodes: vec![plain(serial, size, 0)],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(p).unwrap();
}

#[test]
fn forget_reclaims_shrink_written_by_first_compound_publish() {
    forget_after_first_publish_shrinks(true);
}

#[test]
fn forget_reclaims_shrink_written_by_first_inode_publish() {
    forget_after_first_publish_shrinks(false);
}

fn forget_after_first_publish_shrinks(compound: bool) {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([178; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let serial = 8;
    let old_size = (2 * CELL_BYTES) as u64;
    kernel_lookup_file(&db, mount, serial, old_size);
    let removed = Inode {
        inherited_cutoff: old_size,
        ..plain(serial, CELL_BYTES as u64, 0)
    };
    let published = if compound {
        db.apply(
            source,
            &Changes {
                inodes: vec![removed],
                ..Changes::default()
            },
        )
    } else {
        db.publish(&removed, None, None)
    }
    .unwrap();
    db.reply_attempted(published).unwrap();
    assert_eq!(db.deferred_orphan_counts(), (1, 1));
    // The new row's layer holds nothing the shrink could hide: no step.
    assert_eq!(db.resources().unwrap().counts.shrink_rows, 0);

    db.kernel_forget(mount, serial, 1).unwrap();
    maintain(&db);
    let end = db.resources().unwrap();
    assert_eq!(end.open.orphan_files, 0);
    assert_eq!(end.counts.shrink_rows, 0);
    assert_eq!(
        end.counts.inode_rows, 1,
        "the active tombstone still masks the base"
    );
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn readlink_keeps_lookup_only_orphan_deferred() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([179; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let target = b"../target";
    let serial = 9;
    let symlink = Inode {
        kind: InodeKind::Symlink,
        mode: 0o777,
        ..plain(serial, target.len() as u64, 1)
    };
    let mut cell = Cell {
        offset: 0,
        data: Box::new([0; CELL_BYTES]),
        validity: Box::new([0; MASK_BYTES]),
    };
    cell.data[..target.len()].copy_from_slice(target);
    for bit in 0..target.len() {
        cell.validity[bit / 8] |= 1 << (bit % 8);
    }
    let created = db
        .apply(
            source,
            &Changes {
                inodes: vec![symlink.clone()],
                cell: Some((serial, cell)),
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(created).unwrap();
    let lookup = db.observe_kernel_visit(mount, 1, None, Some(b"link"), |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(symlink.clone()),
            value: (),
        })
    });
    assert!(lookup.result.is_ok());
    let removed = db
        .apply(
            source,
            &Changes {
                detached: Some(serial),
                inodes: vec![Inode {
                    nlink: 0,
                    ..symlink
                }],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(removed).unwrap();
    assert_eq!(db.deferred_orphan_counts(), (1, 1));

    let before = db.diagnostics();
    let (_, kernel) = db.read_kernel_visit(mount, serial, None, 0, 64).unwrap();
    let local = db.source_read(source, serial, 0, 64).unwrap();
    assert_eq!(kernel.unwrap().data, target);
    assert_eq!(local.unwrap().data, target);
    assert_eq!(db.deferred_orphan_counts(), (1, 1));
    let work = db.diagnostics().since(&before);
    assert!(work.statements.iter().all(|kind| kind.rows_changed == 0));

    db.kernel_forget(mount, serial, 1).unwrap();
    maintain(&db);
    assert_eq!(db.deferred_orphan_counts(), (0, 1));
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn deferred_orphan_unlink_then_open_read_and_forget_after_materialize() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([180; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    // Write local bytes, hold only a kernel lookup, then unlink.
    let mut file = File::new(&db, source, 10, Vec::new());
    file.write(0, b"hello deferred orphan");
    let size = file.expect.len() as u64;
    kernel_lookup_file(&db, mount, 10, size);

    let before_inodes = db.resources().unwrap().counts.inode_rows;
    let mut removed = file.inode(size);
    removed.nlink = 0;
    let p = db
        .apply(
            source,
            &Changes {
                inodes: vec![removed],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(p).unwrap();

    assert_eq!(db.deferred_orphan_counts(), (1, 1));
    assert_eq!(
        db.resources().unwrap().counts.inode_rows,
        before_inodes,
        "deferred unlink must not insert a generation=-1 fs_inode row"
    );
    assert_eq!(db.resources().unwrap().counts.maintenance_targets, 0);

    // Open through held lookup -> materializes generation=-1 and queues ORPHAN.
    let open_obs = db.open_kernel_visit(mount, 1, 10, false, |rows, _| {
        let seen = rows.inode(10)?.expect("deferred orphan visible to open");
        assert_eq!(seen.nlink, 0);
        assert_eq!(seen.size, size);
        Ok(KernelDecision::Finished {
            inode: Some(seen),
            value: (),
        })
    });
    assert!(open_obs.result.is_ok());
    let open = open_obs.open_candidate.unwrap();
    assert_eq!(db.deferred_orphan_counts(), (0, 1));
    assert_eq!(
        db.resources().unwrap().counts.inode_rows,
        before_inodes + 1,
        "open must materialize generation=-1 row"
    );
    assert_eq!(db.resources().unwrap().counts.maintenance_targets, 1);

    // Read through descriptor gets the exact written bytes.
    let (_, local) = db
        .read_kernel_visit(mount, 10, Some(open.owner_id()), 0, 64)
        .unwrap();
    assert_eq!(local.unwrap().data, b"hello deferred orphan");

    // Close descriptor, then FORGET after materialize (queued path cleans up).
    db.close_file(open).unwrap();
    db.kernel_forget(mount, 10, 1).unwrap();
    maintain(&db);

    let end = db.resources().unwrap();
    assert_eq!(end.open.orphan_files, 0);
    assert_eq!(end.counts.maintenance_targets, 0);
    assert_eq!(end.counts.payload_cells, 0);
    assert_eq!(end.counts.inode_rows, before_inodes);

    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn deferred_orphan_fast_forget_and_unlink_rollback() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([181; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    // 1) Clean active-only unlink + FORGET: FORGET begins zero SQLite transactions.
    kernel_lookup_file(&db, mount, 20, 128);
    unlink_with_lookup(&db, source, 20, 128);
    assert_eq!(db.deferred_orphan_counts(), (1, 1));
    let before_forget = db.diagnostics();
    db.kernel_forget(mount, 20, 1).unwrap();
    let forget_work = db.diagnostics().since(&before_forget);
    assert_eq!(
        forget_work.statements[StatementKind::Begin as usize].executions,
        0,
        "clean active-only deferred FORGET must not begin a SQLite transaction"
    );
    assert_eq!(db.deferred_orphan_counts(), (0, 1));
    assert_eq!(db.resources().unwrap().open.orphan_files, 0);

    // 2) A payload failure before deferral leaves no orphan entry.
    let temp_tight = Temp::new();
    let tight = Overlay::create(
        &temp_tight.0.join("overlay.sqlite"),
        ProfileConfig {
            pager_kib: 4096,
            max_pages: Some(32),
        },
    )
    .unwrap();
    tight.open_workspace([182; 32]).unwrap();
    let tmount = tight.create_kernel_mount(1).unwrap();
    let tsource = tight.acquire_base_source(1).unwrap();
    kernel_lookup_file(&tight, tmount, 21, 64);

    // The oversized payload on another serial fails before the detach pass.
    let mut big = plain(22, WRITE_WINDOW as u64, 1);
    big.born = 1;
    let err = tight.apply(
        tsource,
        &Changes {
            inodes: vec![plain(21, 64, 0), big],
            write: Some(PayloadWrite {
                serial: 22,
                offset: 0,
                data: Arc::from(vec![0xCD_u8; WRITE_WINDOW]),
            }),
            ..Changes::default()
        },
    );
    assert!(err.is_err());
    assert_eq!(tight.deferred_orphan_counts(), (0, 0));
    assert_eq!(tight.resources().unwrap().open.orphan_files, 0);

    tight.kernel_forget(tmount, 21, 1).unwrap();
    tight.release_base_source(tsource).unwrap();
    tight.close().unwrap();

    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn rejected_kernel_entry_rolls_back_a_lookup_only_detach() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([186; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    // A different orphan already occupies the deferred index.
    kernel_lookup_file(&db, mount, 20, 128);
    unlink_with_lookup(&db, source, 20, 128);
    let retained = db.source_inode(source, 20).unwrap().unwrap();
    assert_eq!((retained.nlink, retained.size), (0, 128));
    assert_eq!(db.deferred_orphan_counts(), (1, 1));

    let serial = 21;
    let name = b"victim";
    let linked = db
        .apply(
            source,
            &Changes {
                inodes: vec![plain(serial, 64, 1)],
                directory_entries: vec![DirectoryEntryChange {
                    parent: 1,
                    name: name.to_vec(),
                    binding: Binding::Bound {
                        serial,
                        inherited: false,
                    },
                }],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(linked).unwrap();
    kernel_lookup_file(&db, mount, serial, 64);
    let before_inode = db.source_inode(source, serial).unwrap().unwrap();
    let before_binding = db.directory_entry(1, name).unwrap().unwrap();
    let before_revision = db.state().unwrap().revision;
    let before_work = db.diagnostics();

    // The mutation unlinks the inode, then attempts an entry reply. Entry
    // validation runs after apply_checked has staged the lookup-only detach.
    let failed = db.mutate_kernel_visit(mount, 1, 1, None, |rows, _| {
        let mut removed = rows.inode(serial)?.unwrap();
        removed.nlink = 0;
        Ok(Some((
            Changes {
                detached: Some(serial),
                inodes: vec![removed],
                directory_entries: vec![DirectoryEntryChange {
                    parent: 1,
                    name: name.to_vec(),
                    binding: Binding::Removed { inherited: false },
                }],
                ..Changes::default()
            },
            KernelEffect::Entry {
                serial,
                parent: 1,
                directory: false,
            },
        )))
    });
    assert!(matches!(
        failed,
        Err(OverlayError::Invalid("kernel entry final"))
    ));
    let work = db.diagnostics().since(&before_work);
    assert_eq!(work.statements[StatementKind::Begin as usize].executions, 1);
    assert_eq!(
        work.statements[StatementKind::Rollback as usize].executions,
        1
    );

    assert_eq!(db.deferred_orphan_counts(), (1, 1));
    assert_eq!(db.source_inode(source, 20).unwrap(), Some(retained));
    assert_eq!(db.source_inode(source, serial).unwrap(), Some(before_inode));
    assert_eq!(db.directory_entry(1, name).unwrap(), Some(before_binding));
    assert_eq!(db.state().unwrap().revision, before_revision);
    let now = db.resources().unwrap();
    assert_eq!(now.open.orphan_files, 1);
    assert_eq!(now.counts.reply_tickets, 0);

    db.kernel_forget(mount, serial, 1).unwrap();
    db.kernel_forget(mount, 20, 1).unwrap();
    maintain(&db);
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn deferred_orphan_nospace_on_open_materialization_keeps_orphan_deferred() {
    let temp = Temp::new();
    // Fill pages up to the quota so the subsequent open's generation=-1 INSERT hits DiskFull.
    let mut max_pages = 40_u32;
    let db = loop {
        let path = temp.0.join(format!("overlay-{max_pages}.sqlite"));
        let candidate = Overlay::create(
            &path,
            ProfileConfig {
                pager_kib: 4096,
                max_pages: Some(max_pages),
            },
        )
        .unwrap();
        candidate.open_workspace([183; 32]).unwrap();
        let mount = candidate.create_kernel_mount(1).unwrap();
        let source = candidate.acquire_base_source(1).unwrap();
        kernel_lookup_file(&candidate, mount, 30, 64);
        if candidate
            .apply(
                source,
                &Changes {
                    inodes: vec![plain(30, 64, 0)],
                    ..Changes::default()
                },
            )
            .is_ok()
        {
            // Fill remaining free pages with unrelated files until writes fail.
            let mut s = 1000_u64;
            let mut filled = 0_usize;
            while !full(put(
                &candidate,
                source,
                plain(s, 4096, 1),
                Some((0, pattern(4096, s as u8))),
            )) {
                s += 1;
                filled += 1;
                if filled > 200 {
                    break;
                }
            }
            // Also pack tiny inode rows until a single fs_inode INSERT fails.
            let mut k = 50_000_u64;
            while !full(put(&candidate, source, plain(k, 0, 1), None)) {
                k += 1;
                if k > 52_000 {
                    break;
                }
            }
            assert_eq!(candidate.deferred_orphan_counts().0, 1);
            let open_obs = candidate.open_kernel_visit(mount, 9, 30, false, |rows, _| {
                let seen = rows.inode(30)?.expect("deferred orphan still visible");
                Ok(KernelDecision::Finished {
                    inode: Some(seen),
                    value: (),
                })
            });
            if full(open_obs.result.map(|_| ())) {
                // Materialization failed with DiskFull and rolled back: orphan stays deferred.
                assert_eq!(candidate.deferred_orphan_counts().0, 1);
                assert_eq!(candidate.resources().unwrap().open.orphan_files, 1);
                candidate.kernel_forget(mount, 30, 1).unwrap();
                assert_eq!(candidate.deferred_orphan_counts().0, 0);
                candidate.release_base_source(source).unwrap();
                candidate.close().unwrap();
                break candidate;
            }
        }
        max_pages += 8;
        assert!(max_pages <= 80, "could not reach tight DiskFull state");
    };
    db.close_database().unwrap();
}

#[test]
fn deferred_orphan_getattr_from_memory_and_setattr_materializes_first() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([184; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    kernel_lookup_file(&db, mount, 40, 256);
    unlink_with_lookup(&db, source, 40, 256);
    assert_eq!(db.deferred_orphan_counts(), (1, 1));

    // GETATTR through held lookup answers from memory without probing fs_inode(-1).
    let before_source_inode = db.diagnostics();
    let seen_direct = db.source_inode(source, 40).unwrap().unwrap();
    assert_eq!(seen_direct.nlink, 0);
    assert_eq!(seen_direct.size, 256);
    assert_eq!(
        db.diagnostics().since(&before_source_inode).statements[StatementKind::Inode as usize]
            .attempts,
        0,
        "source_inode on deferred orphan must answer from memory with zero Inode SQL"
    );

    let getattr_obs = db.observe_kernel_visit(mount, 40, None, None, |rows, _| {
        let before_rows_inode = db.diagnostics();
        let seen = rows.inode(40)?.expect("deferred orphan visible to getattr");
        assert_eq!(
            db.diagnostics().since(&before_rows_inode).statements[StatementKind::Inode as usize]
                .attempts,
            0,
            "rows.inode on deferred orphan must answer from memory without SQL"
        );
        assert_eq!(seen.nlink, 0);
        assert_eq!(seen.size, 256);
        Ok(KernelDecision::Finished {
            inode: None,
            value: (),
        })
    });
    assert!(getattr_obs.result.is_ok());
    assert_eq!(db.deferred_orphan_counts(), (1, 1));

    // SETATTR through held lookup materializes generation=-1 first.
    let before_inodes = db.resources().unwrap().counts.inode_rows;
    let applied = db
        .mutate_kernel_visit(mount, 1, 40, None, |rows, _| {
            let mut updated = rows.inode(40)?.expect("deferred orphan visible to setattr");
            updated.mode = 0o600;
            Ok(Some((
                Changes {
                    inodes: vec![updated],
                    ..Changes::default()
                },
                KernelEffect::None,
            )))
        })
        .unwrap()
        .unwrap();
    db.reply_attempted(applied.publication).unwrap();

    assert_eq!(db.deferred_orphan_counts(), (0, 1));
    assert_eq!(
        db.resources().unwrap().counts.inode_rows,
        before_inodes + 1,
        "SETATTR must materialize the generation=-1 row first"
    );
    let changed = db.source_inode(source, 40).unwrap().unwrap();
    assert_eq!(
        (changed.mode, changed.nlink, changed.size),
        (0o600, 0, 256),
        "the change is not in the row the removed file is read from"
    );

    db.kernel_forget(mount, 40, 1).unwrap();
    maintain(&db);
    assert_eq!(db.resources().unwrap().open.orphan_files, 0);
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn deferred_orphan_cap_overflow_and_mixed_forgets_match_main_counts() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([185; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    let overflow = MAX_DEFERRED_ORPHANS as u64;
    let total = MAX_DEFERRED_ORPHANS as u64 + overflow;
    for i in 0..total {
        let serial = 1000 + i;
        kernel_lookup_file(&db, mount, serial, 32);
        unlink_with_lookup(&db, source, serial, 32);
    }

    assert_eq!(
        db.deferred_orphan_counts(),
        (MAX_DEFERRED_ORPHANS, MAX_DEFERRED_ORPHANS),
        "deferred orphans must never exceed MAX_DEFERRED_ORPHANS"
    );
    let mid = db.resources().unwrap();
    assert_eq!(mid.open.orphan_files, total);
    assert_eq!(
        mid.counts.maintenance_targets, 0,
        "overflow lookup-only orphans must not enqueue ORPHAN (byte-identical to main)"
    );
    // Every unlink writes an active tombstone. Only overflow writes a
    // generation=-1 inode row while the lookups remain held.
    assert_eq!(mid.counts.inode_rows, total + overflow);

    // FORGET in interleaved order across deferred and overflow entries.
    for i in (0..total).step_by(2) {
        db.kernel_forget(mount, 1000 + i, 1).unwrap();
    }
    for i in (1..total as usize).step_by(2).rev() {
        db.kernel_forget(mount, 1000 + i as u64, 1).unwrap();
    }
    maintain(&db);

    let end = db.resources().unwrap();
    assert_eq!(db.deferred_orphan_counts(), (0, MAX_DEFERRED_ORPHANS));
    assert_eq!(end.open.orphan_files, 0);
    assert_eq!(
        end.counts.inode_rows, total,
        "only active tombstones remain"
    );
    assert_eq!(end.counts.payload_cells, 0);
    assert_eq!(end.counts.maintenance_targets, 0);

    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn deferred_orphan_terminal_unmount_disposes_cleanly() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([186; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    for serial in 2000..2010 {
        kernel_lookup_file(&db, mount, serial, 16);
        unlink_with_lookup(&db, source, serial, 16);
    }
    assert_eq!(db.deferred_orphan_counts(), (10, 10));

    db.close().unwrap();
    db.release_base_source(source).unwrap();
    db.close_database().unwrap();
}

#[test]
fn kernel_forget_batch_updates_counts_reclaims_orphans_and_rolls_back_atomically() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([187; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    // 10: held twice; 11: deferred orphan; 12: materialized payload orphan; 13: held once.
    put(&db, source, plain(12, 64, 1), Some((0, vec![0xAA; 64]))).unwrap();
    kernel_lookup_file(&db, mount, 10, 16);
    kernel_lookup_file(&db, mount, 10, 16);
    kernel_lookup_file(&db, mount, 11, 16);
    unlink_with_lookup(&db, source, 11, 16);
    kernel_lookup_file(&db, mount, 12, 64);
    kernel_lookup_file(&db, mount, 12, 64);
    unlink_with_lookup(&db, source, 12, 64);
    kernel_lookup_file(&db, mount, 13, 16);
    assert_eq!(db.resources().unwrap().open.kernel_entries, 5);

    // Failures must roll back prior decrements in the same batch.
    assert!(matches!(
        db.kernel_forget_batch(mount, &[(10, 1), (13, 2)]),
        Err(OverlayError::Invalid("kernel lookup underflow"))
    ));
    assert!(matches!(
        db.kernel_forget_batch(mount, &[(10, 1), (999, 1)]),
        Err(OverlayError::Stale)
    ));
    assert!(matches!(
        db.kernel_forget_batch(mount, &[(10, 1), (13, 0)]),
        Err(OverlayError::Invalid("zero kernel forget"))
    ));
    assert_eq!(db.resources().unwrap().open.kernel_entries, 5);

    // One batch drops deferred & materialized orphans together in at most 1 transaction.
    let before_orphan_batch = db.diagnostics();
    db.kernel_forget_batch(mount, &[(10, 1), (11, 1), (12, 2)])
        .unwrap();
    let orphan_work = db.diagnostics().since(&before_orphan_batch);
    assert_eq!(
        orphan_work.statements[StatementKind::Begin as usize].executions,
        1
    );
    assert_eq!(db.resources().unwrap().open.kernel_entries, 3);
    // One orphan was reclaimed inline; the second stays queued for maintain().
    assert_eq!(db.deferred_orphan_counts(), (1, 2));
    maintain(&db);
    assert_eq!(db.deferred_orphan_counts(), (0, 2));
    assert_eq!(db.resources().unwrap().counts.payload_cells, 0);

    // Pure lookup drops start zero SQLite transactions, and 10 still had count 1 left.
    let before_pure = db.diagnostics();
    db.kernel_forget_batch(mount, &[(10, 1), (13, 1)]).unwrap();
    let pure_work = db.diagnostics().since(&before_pure);
    assert_eq!(
        pure_work.statements[StatementKind::Begin as usize].executions,
        0
    );
    assert_eq!(db.resources().unwrap().open.kernel_entries, 1);

    db.revoke_kernel_mount(mount).unwrap();
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn release_kernel_mount_batches_100_and_65536_lookups_in_o1_transaction() {
    // 1) 100 lookups + open files (including unlinked payload orphan) + open directory.
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([188; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    put(&db, source, plain(100, 64, 1), Some((0, vec![0xBB; 64]))).unwrap();
    for serial in 100..200_u64 {
        kernel_lookup_file(&db, mount, serial, 64);
    }
    let open_ro = db
        .open_kernel_visit(mount, 901, 100, false, |_, _| {
            Ok(KernelDecision::Finished {
                inode: Some(plain(100, 64, 1)),
                value: (),
            })
        })
        .open_candidate
        .unwrap()
        .owner_id();
    unlink_with_lookup(&db, source, 100, 64);
    let open_rw = db
        .open_kernel_visit(mount, 902, 101, true, |_, _| {
            Ok(KernelDecision::Finished {
                inode: Some(plain(101, 64, 1)),
                value: (),
            })
        })
        .open_candidate
        .unwrap()
        .owner_id();
    let open_dir = db
        .opendir_kernel_visit(mount, 903, 1, |_, _| {
            Ok(KernelDecision::Finished {
                inode: Some(Inode {
                    serial: 1,
                    kind: InodeKind::Directory,
                    mode: 0o755,
                    mtime_seconds: 1,
                    mtime_nanoseconds: 2,
                    nlink: 2,
                    size: 0,
                    inherited_cutoff: 0,
                    born: 0,
                    entries: 0,
                    subdirs: 0,
                }),
                value: (),
            })
        })
        .directory_candidate
        .unwrap()
        .owner_id();

    let lookups_100: Vec<(u64, u64)> = (100..200_u64).map(|serial| (serial, 1)).collect();
    assert!(matches!(
        db.release_kernel_mount(mount, &[(100, open_ro), (101, 999_999)], &[], &[]),
        Err(OverlayError::Stale)
    ));
    let before_open = db.resources().unwrap().open;
    assert_eq!(
        (
            before_open.file_handles,
            before_open.directory_handles,
            before_open.kernel_entries
        ),
        (2, 1, 101)
    );

    let before_100 = db.diagnostics();
    db.release_kernel_mount(
        mount,
        &[(100, open_ro), (101, open_rw)],
        &[(1, open_dir)],
        &lookups_100,
    )
    .unwrap();
    let work_100 = db.diagnostics().since(&before_100);
    assert_eq!(
        work_100.statements[StatementKind::Begin as usize].executions,
        1
    );
    let after_100 = db.resources().unwrap();
    assert_eq!(
        (
            after_100.open.file_handles,
            after_100.open.directory_handles,
            after_100.open.kernel_entries
        ),
        (0, 0, 1)
    );
    assert_eq!(after_100.counts.payload_cells, 0);
    db.revoke_kernel_mount(mount).unwrap();
    db.release_base_source(source).unwrap();
    db.close().unwrap();

    // 2) 65,536 clean lookups release in one job and 0 SQLite transactions.
    let temp64 = Temp::new();
    let db64 = temp64.db();
    db64.open_workspace([189; 32]).unwrap();
    let mount64 = db64.create_kernel_mount(1).unwrap();
    let mut lookups_64k = Vec::with_capacity(65_536);
    for serial in 10..65_546_u64 {
        kernel_lookup_file(&db64, mount64, serial, 0);
        lookups_64k.push((serial, 1));
    }
    assert_eq!(db64.resources().unwrap().open.kernel_entries, 65_537);

    let before_64k = db64.diagnostics();
    db64.release_kernel_mount(mount64, &[], &[], &lookups_64k)
        .unwrap();
    let work_64k = db64.diagnostics().since(&before_64k);
    assert_eq!(
        work_64k.statements[StatementKind::Begin as usize].executions,
        0
    );
    assert_eq!(db64.resources().unwrap().open.kernel_entries, 1);
    db64.revoke_kernel_mount(mount64).unwrap();
    db64.close().unwrap();
}
