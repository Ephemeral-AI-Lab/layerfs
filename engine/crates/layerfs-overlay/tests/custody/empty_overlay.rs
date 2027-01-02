//! A path this Workspace did not touch is read without a statement
//! (`namespace/touched.rs`): parity with the statements, rollback, the limit of
//! what is remembered, and forgetting.
use crate::support::fixture as payload_support;
use layerfs_overlay::*;
use payload_support::{forget_rows, Temp};
use std::collections::BTreeMap;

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
    }
}

fn stmt_attempts(work: &DatabaseWork, kind: StatementKind) -> u64 {
    work.statements[kind as usize].attempts
}

fn stmt_executions(work: &DatabaseWork, kind: StatementKind) -> u64 {
    work.statements[kind as usize].executions
}

pub(crate) fn drained(db: &Overlay) {
    let mut cursor = MaintenanceCursor::default();
    while let Some(step) = db.maintain(cursor).unwrap() {
        cursor = step.cursor;
    }
}
/// What each read path answers about directory 1, its name `a` and file 2,
/// live and under the capture it returns.
fn answers(
    db: &Overlay,
    mount: KernelMount,
    source: BaseSource,
    (directory, file): (u64, u64),
) -> (impl PartialEq + std::fmt::Debug, Capture) {
    let lookup = db.observe_kernel_visit(mount, 1, None, Some(b"a"), |rows, _| {
        assert_eq!(rows.inode(1)?, None);
        let nl = rows.name(1, b"a")?;
        assert_eq!(nl.active, None);
        assert_eq!(nl.lower, None);
        Ok(KernelDecision::Finished {
            inode: None,
            value: (),
        })
    });
    assert!(lookup.result.is_ok());
    let getattr = db.observe_kernel_visit(mount, 2, None, None, |rows, _| {
        assert_eq!(rows.inode(2)?, None);
        Ok(KernelDecision::Finished {
            inode: None,
            value: (),
        })
    });
    assert!(getattr.result.is_ok());
    let page = || {
        let read = KernelDirectoryRead {
            offset: 0,
            after: None,
            attributes: false,
            names: PAGE_ROWS,
        };
        let page = db
            .read_kernel_directory_visit(mount, 1, directory, &read)
            .unwrap();
        let local = &page.local;
        (
            local.parent_inode.clone(),
            local.active.clone(),
            local.captured.clone(),
            page.local_inodes.clone(),
            page.local_kinds.clone(),
        )
    };
    let active = db.source_rows(source).unwrap().active();
    let live = (
        db.read_kernel_visit(mount, 2, Some(file), 0, 4096).unwrap(),
        db.source_inode(source, 2).unwrap(),
        db.source_directory_entry(source, 1, b"a").unwrap(),
        db.source_directory_entries(source, 1, active, None)
            .unwrap(),
        db.directory_entry(1, b"a").unwrap(),
        db.source_read(source, 2, 0, 4096).unwrap(),
        page(),
    );
    let capture = db.capture().unwrap();
    let captured = (db.captured_read(capture, 2, 0, 4096).unwrap(), page());
    ((live, captured), capture)
}
/// The capture fails and what it held folds back.
fn fail(db: &Overlay, capture: Capture) {
    db.resolve_failed_capture(capture).unwrap();
    drained(db);
}
/// Statements of the three kinds that read a path, since `before`.
fn path_statements(db: &Overlay, before: &DatabaseWork) -> [u64; 3] {
    let after = db.diagnostics();
    [
        StatementKind::Inode,
        StatementKind::DirectoryEntry,
        StatementKind::Payload,
    ]
    .map(|kind| stmt_attempts(&after, kind) - stmt_attempts(before, kind))
}
fn disk_full(result: Result<Publication, OverlayError>) -> bool {
    result
        .as_ref()
        .is_err_and(|e| e.is_sqlite_full() || matches!(e, OverlayError::NoSpace { .. }))
}

#[test]
fn an_untouched_path_is_read_without_a_statement_and_has_parity() {
    let temp = Temp::new();
    let db = Overlay::create(
        &temp.0.join("overlay.sqlite"),
        ProfileConfig {
            pager_kib: 4096,
            // Room for a few rows; a whole write window does not fit.
            max_pages: Some(32),
        },
    )
    .unwrap();
    assert_eq!(db.profile().cache_size, -4096);

    db.open_workspace([7; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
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

    // Every read on an untouched overlay: LOOKUP, GETATTR, OPEN, READ, READDIR, captured window.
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

    let handles = (dir.owner_id(), open_file.owner_id());
    let (untouched, capture) = answers(&db, mount, source, handles);
    assert_eq!(
        path_statements(&db, &before),
        [0; 3],
        "an untouched overlay runs no Inode, DirectoryEntry or Payload statement"
    );
    assert_eq!(
        stmt_executions(&db.diagnostics(), StatementKind::Begin),
        0,
        "untouched overlay must execute zero BEGIN statements before any write"
    );
    assert!(!db.overlay_write_seen());
    fail(&db, capture);

    // A write elsewhere gives this path no row: it is still read without one.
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

    let before = db.diagnostics();
    let (answered, capture) = answers(&db, mount, source, handles);
    assert_eq!(answered, untouched);
    assert_eq!(
        path_statements(&db, &before),
        [0; 3],
        "a write to another path adds no statement to this one"
    );
    fail(&db, capture);

    // A failed job wrote rows of these very paths: it leaves none, but each
    // read has to look now, and answers the same.
    let mut grown = inode(2, InodeKind::File);
    grown.size = WRITE_WINDOW as u64;
    let failed = db.apply(
        source,
        &Changes {
            inodes: vec![inode(1, InodeKind::Directory), grown],
            directory_entries: vec![DirectoryEntryChange {
                parent: 1,
                name: b"b".to_vec(),
                binding: Binding::Bound {
                    serial: 2,
                    inherited: false,
                },
            }],
            write: Some(PayloadWrite {
                serial: 2,
                offset: 0,
                data: std::sync::Arc::from(vec![0xAB_u8; WRITE_WINDOW]),
            }),
            ..Changes::default()
        },
    );
    assert!(disk_full(failed));
    let before = db.diagnostics();
    let (answered, capture) = answers(&db, mount, source, handles);
    assert_eq!(answered, untouched);
    let ran = path_statements(&db, &before);
    assert!(
        ran[0] > 0 && ran[1] > 0,
        "a marked path is read with statements: {ran:?}"
    );
    fail(&db, capture);

    db.kernel_close_file(mount, open_file.serial(), open_file.owner_id())
        .unwrap();
    db.close_kernel_directory(mount, 1, dir.owner_id()).unwrap();
    db.kernel_forget_owner(mount, 2, 1, None).unwrap();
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
    let mount = db.create_kernel_mount_named(1, false).unwrap();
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
        disk_full(err),
        "oversized payload under tight max_pages must roll back with DiskFull/NoSpace"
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
        .read_kernel_directory_visit(
            mount,
            1,
            dir.owner_id(),
            &KernelDirectoryRead {
                offset: 0,
                after: None,
                attributes: false,
                names: PAGE_ROWS,
            },
        )
        .unwrap();
    assert!(page.local.active.is_empty());
    assert!(page.local.captured.is_empty());
    assert!(page.local_inodes.is_empty() && page.local_kinds.is_empty());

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

/// A job whose only write is one inode row is one statement. When the file is
/// full it leaves nothing behind, like every other job.
#[test]
fn a_lone_row_that_finds_no_room_leaves_the_file_as_it_was() {
    let temp = Temp::new();
    let config = ProfileConfig {
        pager_kib: 4096,
        max_pages: Some(32),
    };
    let db = Overlay::create(&temp.0.join("overlay.sqlite"), config).unwrap();
    db.open_workspace([7; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mode = |serial: u64, mode: u16| {
        let row = Inode {
            mode,
            ..inode(serial, InodeKind::File)
        };
        let changes = Changes {
            inodes: vec![row],
            ..Changes::default()
        };
        db.apply(source, &changes)
    };
    let mut last = 1;
    let refused = loop {
        last += 1;
        match mode(last, 0o600) {
            Ok(publication) => db.reply_attempted(publication).unwrap(),
            Err(refused) => break refused,
        }
    };
    assert!(last > 100, "{last}");
    assert!(disk_full(Err(refused)));
    assert_eq!(
        stmt_attempts(&db.diagnostics(), StatementKind::Begin),
        0,
        "one statement needs no transaction around it"
    );
    assert!(!db.broken());
    // The refused row is not there, the others are, and one of them can
    // still be changed in its place.
    db.reply_attempted(mode(last - 1, 0o640).unwrap()).unwrap();
    forget_rows(&db);
    assert_eq!(db.source_inode(source, last).unwrap(), None);
    for serial in 2..last {
        let row = db.source_inode(source, serial).unwrap().unwrap();
        let expected = if serial == last - 1 { 0o640 } else { 0o600 };
        assert_eq!((row.serial, row.mode), (serial, expected));
    }
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

pub(crate) fn put(db: &Overlay, source: BaseSource, parent: u64, serial: u64) {
    let publication = db
        .apply(
            source,
            &Changes {
                created: Some(serial),
                inodes: vec![inode(serial, InodeKind::File)],
                directory_entries: vec![DirectoryEntryChange {
                    parent,
                    name: serial.to_string().into_bytes(),
                    binding: Binding::Bound {
                        serial,
                        inherited: false,
                    },
                }],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(publication).unwrap();
}
/// Whether reading the row of `serial` ran a statement, when no copy of it is
/// kept from an earlier job.
fn looked(db: &Overlay, source: BaseSource, serial: u64) -> bool {
    forget_rows(db);
    let before = db.diagnostics();
    db.source_inode(source, serial).unwrap();
    path_statements(db, &before) != [0; 3]
}

/// What is remembered of touched serials is bounded: 4,096 groups of 1,024
/// consecutive ones. A Workspace that spreads its changes wider reads every
/// path with statements again, and no row is ever missed.
#[test]
fn changes_spread_beyond_the_limit_read_every_path_with_statements() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([8; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    // The directory's own group and one for each file.
    for group in 1..4096 {
        put(&db, source, 1, group * 1024);
    }
    assert!(
        !looked(&db, source, 1024 + 1),
        "a serial beside a changed one"
    );
    assert!(looked(&db, source, 1024));
    put(&db, source, 1, 4096 * 1024);
    assert!(looked(&db, source, 1024 + 1));
    for group in [1, 2048, 4095, 4096] {
        let row = db.source_inode(source, group * 1024).unwrap();
        assert_eq!(row.unwrap().serial, group * 1024);
    }
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

/// Once a Commit's rows are reclaimed, its paths are read from the new base
/// without a statement again.
#[test]
fn a_reclaimed_commit_leaves_its_paths_untouched() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([8; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    put(&db, source, 1, 70);
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let source = db.acquire_base_source(2).unwrap();
    put(&db, source, 1, 71);
    db.release_base_source(source).unwrap();
    db.install(capture, [9; 32]).unwrap();
    drained(&db);
    // The later file keeps its row, and with it every mark stays.
    let source = db.acquire_base_source(3).unwrap();
    assert_eq!(db.source_inode(source, 70).unwrap(), None);
    assert!(looked(&db, source, 70));
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    db.install(capture, [10; 32]).unwrap();
    drained(&db);
    assert!(!db.overlay_write_seen());
    let source = db.acquire_base_source(4).unwrap();
    assert!(!looked(&db, source, 70) && !looked(&db, source, 71));
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

/// What a listing of directory 1 shows of its local names, and the bytes the
/// statements of its window bound: 24 for the one that passes the names of a
/// lone generation, 40 for each window beside other generations.
fn listed(db: &Overlay, mount: KernelMount, attributes: bool) -> (Vec<(String, InodeKind)>, u64) {
    let opened = db.opendir_kernel_visit(mount, 100, 1, |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(inode(1, InodeKind::Directory)),
            value: (),
        })
    });
    let directory = opened.directory_candidate.unwrap().owner_id();
    let read = KernelDirectoryRead {
        offset: 2,
        after: None,
        attributes,
        names: PAGE_ROWS,
    };
    let bound = || db.diagnostics().statements[StatementKind::DirectoryEntry as usize].bound_bytes;
    let before = bound();
    let page = db
        .read_kernel_directory_visit(mount, 1, directory, &read)
        .unwrap();
    let bound = bound() - before;
    db.close_kernel_directory(mount, 1, directory).unwrap();
    let kinds: BTreeMap<u64, InodeKind> = if attributes {
        assert!(page.local_kinds.is_empty());
        let rows = page.local_inodes.iter();
        rows.map(|(serial, inode)| (*serial, inode.kind)).collect()
    } else {
        assert!(page.local_inodes.is_empty());
        page.local_kinds.iter().copied().collect()
    };
    let rows = page.local.captured.iter().chain(&page.local.active);
    let names: BTreeMap<_, _> = rows.map(|row| (row.name.clone(), row.serial)).collect();
    let names = names.into_iter().filter_map(|(name, serial)| {
        let name = String::from_utf8(name).unwrap();
        assert_eq!(
            name,
            serial.map_or(name.clone(), |serial| serial.to_string())
        );
        Some((name, kinds[&serial?]))
    });
    (names.collect(), bound)
}
/// A listing shows the same names and kinds when one generation is alone in
/// its table, beside a capture, and while a Commit's rows wait to be retired.
#[test]
fn a_listing_shows_its_local_names_alone_and_beside_other_generations() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([8; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let shows = |serials: &[u64], bound: u64| {
        let names = serials
            .iter()
            .map(|serial| (serial.to_string(), InodeKind::File));
        let names: Vec<_> = names.collect();
        for attributes in [false, true] {
            assert_eq!(listed(&db, mount, attributes), (names.clone(), bound));
        }
    };
    let source = db.acquire_base_source(1).unwrap();
    for serial in 70..73 {
        put(&db, source, 1, serial);
    }
    shows(&[70, 71, 72], 24);
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let source = db.acquire_base_source(2).unwrap();
    put(&db, source, 1, 73);
    let removed = Changes {
        directory_entries: vec![DirectoryEntryChange {
            parent: 1,
            name: b"71".to_vec(),
            binding: Binding::Removed { inherited: true },
        }],
        ..Changes::default()
    };
    let publication = db.apply(source, &removed).unwrap();
    db.reply_attempted(publication).unwrap();
    shows(&[70, 72, 73], 80);
    db.release_base_source(source).unwrap();
    db.install(capture, [9; 32]).unwrap();
    shows(&[73], 40);
    drained(&db);
    shows(&[73], 24);
    db.revoke_kernel_mount(mount).unwrap();
    db.close().unwrap();
}

/// Both point readers see the nearest row, including its inheritance, even
/// when a capture puts the row below the active generation.
#[test]
fn point_reads_share_the_rows_of_the_current_view() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([8; 32]).unwrap();
    let check = |source, name: &[u8], expected| {
        let entry = db.directory_entry(1, name).unwrap();
        assert_eq!(
            entry.as_ref().map(|row| (row.serial, row.inherited)),
            expected
        );
        let before = db.diagnostics();
        assert_eq!(db.source_directory_entry(source, 1, name).unwrap(), entry);
        assert_eq!(db.directory_entry(1, name).unwrap(), entry);
        assert_eq!(path_statements(&db, &before)[1], 0);
    };
    let remove = |source, name: &[u8]| {
        let changes = Changes {
            directory_entries: vec![DirectoryEntryChange {
                parent: 1,
                name: name.to_vec(),
                binding: Binding::Removed { inherited: true },
            }],
            ..Changes::default()
        };
        db.reply_attempted(db.apply(source, &changes).unwrap())
            .unwrap();
    };
    let source = db.acquire_base_source(1).unwrap();
    put(&db, source, 1, 70);
    remove(source, b"base");
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let source = db.acquire_base_source(2).unwrap();
    check(source, b"70", Some((Some(70), false)));
    check(source, b"base", Some((None, true)));
    remove(source, b"70");
    check(source, b"70", Some((None, true)));
    db.release_base_source(source).unwrap();
    fail(&db, capture);
    let source = db.acquire_base_source(3).unwrap();
    check(source, b"base", Some((None, true)));
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    db.install(capture, [9; 32]).unwrap();
    let source = db.acquire_base_source(4).unwrap();
    check(source, b"base", None);
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn cached_cookies_follow_the_directory_lookup_across_opens() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([8; 32]).unwrap();
    let mount = db.create_cached_kernel_mount(1).unwrap();
    let lookup = db.observe_kernel_visit(mount, 1, None, Some(b"dir"), |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(inode(2, InodeKind::Directory)),
            value: (),
        })
    });
    assert!(lookup.result.is_ok());
    let open = |request| {
        db.opendir_kernel_visit(mount, request, 2, |_, _| {
            Ok(KernelDecision::Finished {
                inode: Some(inode(2, InodeKind::Directory)),
                value: (),
            })
        })
        .directory_candidate
        .unwrap()
        .owner_id()
    };
    let close = |handle| db.close_kernel_directory(mount, 2, handle).unwrap();
    let page = |handle, offset| {
        let read = KernelDirectoryRead {
            offset,
            after: None,
            attributes: false,
            names: PAGE_ROWS,
        };
        db.read_kernel_directory_visit(mount, 2, handle, &read)
            .unwrap()
    };
    let pages = || db.resources().unwrap().open.cookie_pages;
    let first = open(100);
    let mut offer = db.offer_kernel_cookies(&page(first, 0)).unwrap();
    offer.mark_exhausted();
    db.publish_kernel_cookies(&offer, &[b"a", b"b"]).unwrap();
    let position = offer.first() + 1;
    assert_eq!(page(first, position).cursor(), &KernelDirectoryCursor::End);
    assert_eq!(
        page(first, position - 1).cursor().after_name(),
        Some(&b"a"[..])
    );
    close(first);
    assert_eq!(pages(), 1);
    let second = open(101);
    assert_eq!(
        page(second, position).cursor().after_name(),
        Some(&b"b"[..])
    );
    // Even with a reader left open, a changing directory retains only the
    // one cached page and the current private reply of an overlapping scan.
    for round in 0..512 {
        let third = open(102 + round);
        let current = page(third, 0);
        assert!(!current.directory().caches_listing());
        let offer = db.offer_kernel_cookies(&current).unwrap();
        db.publish_kernel_cookies(&offer, &[round.to_string()])
            .unwrap();
        assert_eq!(pages(), 2);
        close(third);
        assert_eq!(pages(), 1);
    }
    assert_eq!(
        page(second, position).cursor().after_name(),
        Some(&b"b"[..])
    );
    let restart = db.offer_kernel_cookies(&page(second, 0)).unwrap();
    assert!(restart.rewinds());
    db.publish_kernel_cookies(&restart, &[b"d"]).unwrap();
    assert_eq!(
        page(second, position).cursor(),
        &KernelDirectoryCursor::Rewound
    );
    assert_eq!(pages(), 1);
    let next = db
        .offer_kernel_cookies(&page(second, restart.first()))
        .unwrap();
    db.publish_kernel_cookies(&next, &[b"e"]).unwrap();
    // Replaying the rewind must not detach the rest of the new listing.
    assert!(db.publish_kernel_cookies(&restart, &[b"d"]).is_err());
    assert_eq!(
        page(second, next.first()).cursor().after_name(),
        Some(&b"e"[..])
    );
    assert_eq!(pages(), 2);
    let mut restart = db.offer_kernel_cookies(&page(second, 0)).unwrap();
    assert!(restart.rewinds());
    restart.mark_exhausted();
    db.publish_kernel_cookies(&restart, &[b"1"]).unwrap();
    assert_eq!(
        page(second, position).cursor(),
        &KernelDirectoryCursor::Rewound
    );
    assert_eq!(pages(), 1);
    let last = restart.first();
    assert_eq!(page(second, last).cursor(), &KernelDirectoryCursor::End);
    let source = db.acquire_base_source(1).unwrap();
    put(&db, source, 2, 77);
    db.release_base_source(source).unwrap();
    let changed = page(second, last);
    assert_eq!(changed.cursor().after_name(), Some(&b"1"[..]));
    assert_eq!(changed.local.active[0].name, b"77");
    close(second);
    db.kernel_forget_owner(mount, 2, 1, None).unwrap();
    assert_eq!(pages(), 0);
    db.revoke_kernel_mount(mount).unwrap();
    db.close().unwrap();
}
