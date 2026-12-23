//! Parity and rollback tests for the empty-overlay (`overlay_written`) fast path.
use crate::support::fixture as payload_support;
use layerfs_overlay::*;
use payload_support::Temp;

fn inode(serial: u64, kind: InodeKind) -> Inode {
    Inode {
        serial,
        kind,
        mode: if kind == InodeKind::Directory {
            0o755
        } else {
            0o644
        },
        mtime_seconds: 1,
        mtime_nanoseconds: 2,
        nlink: 1,
        size: 0,
        inherited_cutoff: 0,
        born: 1,
        entries: 0,
        subdirs: 0,
    }
}

fn stmt_attempts(work: &DatabaseWork, kind: StatementKind) -> u64 {
    work.statements[kind as usize].attempts
}

fn stmt_executions(work: &DatabaseWork, kind: StatementKind) -> u64 {
    work.statements[kind as usize].executions
}

#[test]
fn fresh_mount_reaches_first_read_without_a_write_attempt_and_has_parity() {
    let temp = Temp::new();
    let db = Overlay::create(
        &temp.0.join("overlay.sqlite"),
        ProfileConfig {
            pager_kib: 4096,
            max_pages: None,
        },
    )
    .unwrap();
    assert_eq!(db.profile().cache_size, -4096);
    assert_eq!(db.profile().page_size, 16384);

    db.open_workspace([7; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    // The hook detects autocommit writes as well as writes inside a job.
    assert!(!db.overlay_write_seen());

    // Open root directory and lookup serial 2 so GETATTR/OPEN/READ/READDIR can run.
    let dir_obs = db.opendir_kernel_visit(mount, 100, 1, |rows, _| {
        assert_eq!(rows.inode(1)?, None);
        Ok(KernelDecision::Finished {
            inode: Some(inode(1, InodeKind::Directory)),
            value: (),
        })
    });
    assert!(dir_obs.result.is_ok());
    let dir = dir_obs.directory_candidate.unwrap();

    let before = db.diagnostics();

    // Skipped reads on an untouched overlay: LOOKUP, GETATTR, OPEN, READ, READDIR, captured window.
    let lookup_empty = db.observe_kernel_visit(mount, 1, None, Some(b"a"), |rows, _| {
        assert_eq!(rows.inode(1)?, None);
        let nl = rows.name(1, b"a")?;
        assert_eq!(nl.active, None);
        assert_eq!(nl.lower, None);
        Ok(KernelDecision::Finished {
            inode: Some(inode(2, InodeKind::File)),
            value: (),
        })
    });
    assert!(lookup_empty.result.is_ok());

    let getattr_empty = db.observe_kernel_visit(mount, 2, None, None, |rows, _| {
        assert_eq!(rows.inode(2)?, None);
        Ok(KernelDecision::Finished {
            inode: None,
            value: (),
        })
    });
    assert!(getattr_empty.result.is_ok());

    let open_empty = db.open_kernel_visit(mount, 101, 2, false, |rows, _| {
        assert_eq!(rows.inode(2)?, None);
        Ok(KernelDecision::Finished {
            inode: Some(inode(2, InodeKind::File)),
            value: (),
        })
    });
    assert!(open_empty.result.is_ok());
    let open_file = open_empty.open_candidate.unwrap();

    let kernel_read_empty = db
        .read_kernel_visit(mount, 2, Some(open_file.owner_id()), 0, 4096)
        .unwrap();
    let source_inode_empty = db.source_inode(source, 2).unwrap();
    let source_entry_empty = db.source_directory_entry(source, 1, b"a").unwrap();
    let active_gen = db.source_rows(source).unwrap().active();
    let source_entries_empty = db
        .source_directory_entries(source, 1, active_gen, None)
        .unwrap();
    let dir_entry_empty = db.directory_entry(1, b"a").unwrap();
    let read_empty = db.source_read(source, 2, 0, 4096).unwrap();
    let page_empty = db
        .read_kernel_directory_visit(mount, 1, dir.owner_id(), 0, None, false)
        .unwrap();

    // Also exercise captured window while overlay is still empty.
    let capture = db.capture().unwrap();
    let captured_read_empty = db.captured_read(capture, 2, 0, 4096).unwrap();
    let page_with_capture_empty = db
        .read_kernel_directory_visit(mount, 1, dir.owner_id(), 0, None, false)
        .unwrap();

    let after = db.diagnostics();
    assert_eq!(
        stmt_attempts(&after, StatementKind::Inode) - stmt_attempts(&before, StatementKind::Inode),
        0,
        "untouched overlay must issue zero Inode SQL statements"
    );
    assert_eq!(
        stmt_attempts(&after, StatementKind::DirectoryEntry)
            - stmt_attempts(&before, StatementKind::DirectoryEntry),
        0,
        "untouched overlay must issue zero DirectoryEntry SQL statements"
    );
    assert_eq!(
        stmt_attempts(&after, StatementKind::Payload)
            - stmt_attempts(&before, StatementKind::Payload),
        0,
        "untouched overlay must issue zero Payload SQL statements"
    );
    assert_eq!(
        stmt_executions(&after, StatementKind::Begin),
        0,
        "untouched overlay must execute zero BEGIN statements before any write"
    );
    assert!(!db.overlay_write_seen());

    db.resolve_failed_capture(capture).unwrap();
    let mut cursor = MaintenanceCursor::default();
    while let Some(step) = db.maintain(cursor).unwrap() {
        cursor = step.cursor;
    }

    // Perform an unrelated write to flip `overlay_written = true` through `before_write`.
    let pub_token = db
        .apply(
            source,
            &Changes {
                created: Some(999),
                inodes: vec![inode(999, InodeKind::File)],
                directory_entries: vec![DirectoryEntryChange {
                    parent: 888,
                    name: b"unrelated".to_vec(),
                    binding: Binding::Bound {
                        serial: 999,
                        inherited: false,
                    },
                }],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(pub_token).unwrap();
    assert!(db.overlay_write_seen());

    // Re-run every skipped read on the same untouched target (parent=1, name="a", serial=2)
    // and assert parity with the skipped answers.
    let before_written = db.diagnostics();
    let lookup_written = db.observe_kernel_visit(mount, 1, None, Some(b"a"), |rows, _| {
        assert_eq!(rows.inode(1)?, None);
        let nl = rows.name(1, b"a")?;
        assert_eq!(nl.active, None);
        assert_eq!(nl.lower, None);
        Ok(KernelDecision::Finished {
            inode: None,
            value: (),
        })
    });
    assert!(lookup_written.result.is_ok());

    let getattr_written = db.observe_kernel_visit(mount, 2, None, None, |rows, _| {
        assert_eq!(rows.inode(2)?, None);
        Ok(KernelDecision::Finished {
            inode: None,
            value: (),
        })
    });
    assert!(getattr_written.result.is_ok());

    let kernel_read_written = db
        .read_kernel_visit(mount, 2, Some(open_file.owner_id()), 0, 4096)
        .unwrap();
    let source_inode_written = db.source_inode(source, 2).unwrap();
    let source_entry_written = db.source_directory_entry(source, 1, b"a").unwrap();
    let active_gen_written = db.source_rows(source).unwrap().active();
    let source_entries_written = db
        .source_directory_entries(source, 1, active_gen_written, None)
        .unwrap();
    let dir_entry_written = db.directory_entry(1, b"a").unwrap();
    let read_written = db.source_read(source, 2, 0, 4096).unwrap();
    let page_written = db
        .read_kernel_directory_visit(mount, 1, dir.owner_id(), 0, None, false)
        .unwrap();

    let capture2 = db.capture().unwrap();
    let captured_read_written = db.captured_read(capture2, 2, 0, 4096).unwrap();
    let page_with_capture_written = db
        .read_kernel_directory_visit(mount, 1, dir.owner_id(), 0, None, false)
        .unwrap();
    db.resolve_failed_capture(capture2).unwrap();

    let after_written = db.diagnostics();
    assert!(
        stmt_attempts(&after_written, StatementKind::Inode)
            > stmt_attempts(&before_written, StatementKind::Inode),
        "after a write, Inode queries must run against SQLite"
    );
    assert!(
        stmt_attempts(&after_written, StatementKind::DirectoryEntry)
            > stmt_attempts(&before_written, StatementKind::DirectoryEntry),
        "after a write, DirectoryEntry queries must run against SQLite"
    );

    assert_eq!(kernel_read_empty, kernel_read_written);
    assert_eq!(source_inode_empty, source_inode_written);
    assert_eq!(source_entry_empty, source_entry_written);
    assert_eq!(source_entries_empty, source_entries_written);
    assert_eq!(dir_entry_empty, dir_entry_written);
    assert_eq!(read_empty, read_written);
    assert_eq!(captured_read_empty, captured_read_written);
    assert_eq!(
        page_empty.local.parent_inode,
        page_written.local.parent_inode
    );
    assert_eq!(page_empty.local.active, page_written.local.active);
    assert_eq!(page_empty.local.captured, page_written.local.captured);
    assert_eq!(page_empty.local_inodes, page_written.local_inodes);
    assert_eq!(
        page_with_capture_empty.local.active,
        page_with_capture_written.local.active
    );
    assert_eq!(
        page_with_capture_empty.local.captured,
        page_with_capture_written.local.captured
    );
    assert_eq!(
        page_with_capture_empty.local_inodes,
        page_with_capture_written.local_inodes
    );

    db.close_file(open_file).unwrap();
    db.close_kernel_directory(mount, 1, dir.owner_id()).unwrap();
    db.kernel_forget(mount, 2, 1).unwrap();
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn rolled_back_first_write_restores_empty_overlay_hint() {
    let temp = Temp::new();
    // Tight page quota so the first INSERT into fs_inode runs (triggering
    // `before_write` and BEGIN IMMEDIATE) and the subsequent 256 KiB payload
    // write hits SQLITE_FULL and rolls the transaction back cleanly.
    let db = Overlay::create(
        &temp.0.join("overlay.sqlite"),
        ProfileConfig {
            pager_kib: 4096,
            max_pages: Some(32),
        },
    )
    .unwrap();
    db.open_workspace([9; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let dir_obs = db.opendir_kernel_visit(mount, 100, 1, |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(inode(1, InodeKind::Directory)),
            value: (),
        })
    });
    assert!(dir_obs.result.is_ok());
    let dir = dir_obs.directory_candidate.unwrap();

    let mut big = inode(50, InodeKind::File);
    big.size = WRITE_WINDOW as u64;
    let err = db.apply(
        source,
        &Changes {
            created: Some(50),
            inodes: vec![big],
            write: Some(PayloadWrite {
                serial: 50,
                offset: 0,
                data: std::sync::Arc::from(vec![0xAB_u8; WRITE_WINDOW]),
            }),
            ..Changes::default()
        },
    );
    assert!(
        err.as_ref()
            .is_err_and(|e| e.is_sqlite_full() || matches!(e, OverlayError::NoSpace { .. })),
        "oversized payload under tight max_pages must roll back with DiskFull/NoSpace, got {err:?}"
    );
    assert!(
        stmt_executions(&db.diagnostics(), StatementKind::Begin) >= 1,
        "first write must have begun a SQLite transaction"
    );
    assert_eq!(
        stmt_executions(&db.diagnostics(), StatementKind::Commit),
        0,
        "rolled-back first write must not commit"
    );
    assert!(
        stmt_attempts(&db.diagnostics(), StatementKind::Inode) >= 1,
        "first write must have executed at least one Inode write statement before failing"
    );
    assert!(!db.overlay_write_seen());

    let before = db.diagnostics();
    assert_eq!(db.source_inode(source, 50).unwrap(), None);
    assert_eq!(db.source_directory_entry(source, 1, b"x").unwrap(), None);
    assert_eq!(db.directory_entry(1, b"x").unwrap(), None);
    assert_eq!(db.source_read(source, 50, 0, 4096).unwrap(), None);
    let page = db
        .read_kernel_directory_visit(mount, 1, dir.owner_id(), 0, None, false)
        .unwrap();
    assert!(page.local.active.is_empty());
    assert!(page.local.captured.is_empty());
    assert!(page.local_inodes.is_empty());

    let after = db.diagnostics();
    assert_eq!(
        stmt_attempts(&after, StatementKind::Inode) - stmt_attempts(&before, StatementKind::Inode),
        0,
        "rolled-back first write must restore empty-overlay hint for Inode reads"
    );
    assert_eq!(
        stmt_attempts(&after, StatementKind::DirectoryEntry)
            - stmt_attempts(&before, StatementKind::DirectoryEntry),
        0,
        "rolled-back first write must restore empty-overlay hint for DirectoryEntry reads"
    );

    db.close_kernel_directory(mount, 1, dir.owner_id()).unwrap();
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn unbounded_overlay_uses_16k_pages_explicit_quota_uses_4k_and_templates_accept_both() {
    let temp = Temp::new();
    let template_16k = temp.0.join("template-16k.sqlite");
    let db_16k = Overlay::create(
        &template_16k,
        ProfileConfig {
            pager_kib: 4096,
            max_pages: None,
        },
    )
    .unwrap();
    assert_eq!(db_16k.profile().page_size, 16384);
    db_16k.close_database_file().unwrap();

    let copy_unbounded = Overlay::copy_template_observed(
        &temp.0.join("copy-unbounded.sqlite"),
        ProfileConfig {
            pager_kib: 4096,
            max_pages: None,
        },
        &template_16k,
    )
    .result
    .unwrap();
    assert_eq!(copy_unbounded.profile().page_size, 16384);
    copy_unbounded.close_database().unwrap();

    let copy_bounded_from_16k = Overlay::copy_template_observed(
        &temp.0.join("copy-bounded-from-16k.sqlite"),
        ProfileConfig {
            pager_kib: 4096,
            max_pages: Some(64),
        },
        &template_16k,
    )
    .result
    .unwrap();
    assert_eq!(copy_bounded_from_16k.profile().page_size, 16384);
    copy_bounded_from_16k.close_database().unwrap();

    let template_4k = temp.0.join("template-4k.sqlite");
    let db_4k = Overlay::create(
        &template_4k,
        ProfileConfig {
            pager_kib: 4096,
            max_pages: Some(32),
        },
    )
    .unwrap();
    assert_eq!(db_4k.profile().page_size, 4096);
    db_4k.close_database_file().unwrap();

    let copy_unbounded_from_4k = Overlay::copy_template_observed(
        &temp.0.join("copy-unbounded-from-4k.sqlite"),
        ProfileConfig {
            pager_kib: 4096,
            max_pages: None,
        },
        &template_4k,
    )
    .result
    .unwrap();
    assert_eq!(copy_unbounded_from_4k.profile().page_size, 4096);
    copy_unbounded_from_4k.close_database().unwrap();
}
