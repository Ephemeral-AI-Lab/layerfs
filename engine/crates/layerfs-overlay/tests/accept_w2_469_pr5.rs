//! Independent acceptance tests for W2-469-PR5 (#469 Step 10).
#[path = "support/mod.rs"]
mod support;

use layerfs_overlay::*;
use rusqlite::{Connection, OpenFlags};
use std::{path::Path, sync::Arc};
use support::fixture::{
    claims, committed, kernel_close_open_file, kernel_open_file, noise, part, pattern, rows, File,
    Temp,
};

const KIND_SWEEP: i64 = 4;
const ORPHAN_DOMAIN: i64 = -1;
const TURNS: usize = 2000;

#[derive(Debug, Eq, PartialEq)]
struct TaskRow {
    kind: i64,
    resource: i64,
    target: i64,
    phase: i64,
    cursor: i64,
    aux: i64,
    bound: i64,
}

fn db_path(temp: &Temp) -> std::path::PathBuf {
    temp.0.join("overlay.sqlite")
}

fn open_ro(path: &Path) -> Connection {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

fn read_tasks(conn: &Connection) -> Vec<TaskRow> {
    let mut stmt = conn
        .prepare(
            "SELECT kind, resource, target, phase, cursor, aux, bound
             FROM cleanup_task ORDER BY kind, resource, target",
        )
        .unwrap();
    stmt.query_map([], |r| {
        Ok(TaskRow {
            kind: r.get(0)?,
            resource: r.get(1)?,
            target: r.get(2)?,
            phase: r.get(3)?,
            cursor: r.get(4)?,
            aux: r.get(5)?,
            bound: r.get(6)?,
        })
    })
    .unwrap()
    .map(|r| r.unwrap())
    .collect()
}

fn read_data_gens(conn: &Connection, serial: i64) -> Vec<i64> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT generation FROM fs_data WHERE inode=?1 ORDER BY generation")
        .unwrap();
    stmt.query_map([serial], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn read_inode_gens(conn: &Connection, serial: i64) -> Vec<(i64, i64, i64)> {
    let mut stmt = conn
        .prepare("SELECT generation, nlink, size FROM fs_inode WHERE inode=?1 ORDER BY generation")
        .unwrap();
    stmt.query_map([serial], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn maintain_all(db: &Overlay) -> usize {
    let mut cursor = MaintenanceCursor::default();
    for steps in 0..TURNS {
        let Some(step) = db.maintain(cursor).unwrap() else {
            return steps;
        };
        assert!(step.work.rows <= 64, "step rows {} > 64", step.work.rows);
        assert!(
            step.work.data_bytes <= 65_536,
            "step data_bytes {} > 65536",
            step.work.data_bytes
        );
        cursor = step.cursor;
    }
    panic!("maintenance did not finish within {TURNS} turns");
}

fn read_full_view(db: &Overlay, open: OpenFile) -> Vec<u8> {
    let mount = db.retained_kernel_mount().unwrap().unwrap();
    let mut data = Vec::new();
    loop {
        let (_, plan) = db
            .read_kernel_visit(
                mount,
                open.serial(),
                Some(open.owner_id()),
                data.len() as u64,
                READ_WINDOW as u32,
            )
            .unwrap();
        let Some(plan) = plan else { return data };
        let size = plan.size as usize;
        let start = plan.offset as usize;
        for (slot, byte) in plan.data.iter().enumerate() {
            let inherited = plan
                .inherited
                .get(slot / 8)
                .is_some_and(|b| b & (1 << (slot % 8)) != 0);
            if start + slot == data.len() {
                data.push(if inherited { 0 } else { *byte });
            }
        }
        if data.len() >= size || plan.data.is_empty() {
            data.truncate(size);
            return data;
        }
    }
}

fn plain(serial: u64, size: u64, nlink: u64) -> Inode {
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
    }
}

fn apply_put(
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
    let pub_token = db.apply(
        source,
        &Changes {
            inodes: vec![inode],
            write,
            ..Changes::default()
        },
    )?;
    db.reply_attempted(pub_token)
}

fn is_disk_full(result: OverlayResult<()>) -> bool {
    match result {
        Ok(()) => false,
        Err(OverlayError::Sql(rusqlite::Error::SqliteFailure(code, _)))
            if code.code == rusqlite::ErrorCode::DiskFull =>
        {
            true
        }
        Err(error) => panic!("unexpected overlay error: {error:?}"),
    }
}

fn active_pages(db: &Overlay) -> u64 {
    let (pages, free) = db.pages().unwrap();
    pages - free
}

fn setup_unlinked_open_file(
    db: &Overlay,
    serial: u64,
    size: usize,
) -> (BaseSource, File<'_>, OpenFile) {
    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(db, source, serial, Vec::new());
    file.write(0, &pattern(size, 11));
    let open = kernel_open_file(db, 1, &file.inode(size as u64), true);
    let mut removed = file.inode(size as u64);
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
    (source, file, open)
}

#[test]
fn schema_is_v42_with_four_cleanup_kinds_and_bound_column() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([1; 32]).unwrap();
    assert_eq!(db.profile().schema_version, 42);
    db.close_database().unwrap();

    let conn = open_ro(&db_path(&temp));
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(user_version, 42);

    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(cleanup_task)")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(1))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert!(
        columns.iter().any(|c| c == "bound"),
        "cleanup_task columns missing bound: {columns:?}"
    );

    assert!(!columns.iter().any(|c| c == "ready"));
    let secondary: i64 = conn
        .query_row(
            "SELECT count(*) FROM pragma_index_list('cleanup_task') WHERE origin != 'pk'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(secondary, 0, "cleanup uses only its primary key");
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='cleanup_task'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        ddl.contains("BETWEEN 1 AND 4"),
        "unexpected cleanup_task CHECK constraint: {ddl}"
    );

    let mem = Connection::open_in_memory().unwrap();
    mem.execute_batch(&ddl).unwrap();
    for kind in 1..=4_i64 {
        mem.execute(
            "INSERT INTO cleanup_task(kind,resource,target,phase,cursor,aux,bound,name)
             VALUES(?1,1,0,0,-1,-1,0,X'')",
            [kind],
        )
        .unwrap();
    }
    for invalid in [0_i64, 5, 6, 7, 8, 9, 12] {
        assert!(
            mem.execute(
                "INSERT INTO cleanup_task(kind,resource,target) VALUES(?1,1,1)",
                [invalid],
            )
            .is_err(),
            "kind {invalid} must be rejected by cleanup_task CHECK"
        );
    }
}

#[test]
fn unlinked_open_file_stays_in_place_without_migration_and_sweeps_to_baseline() {
    let serial = 7_u64;
    let initial_size = 20_000_usize;

    let snap_temp = Temp::new();
    let snap_db = snap_temp.db();
    snap_db.open_workspace([2; 32]).unwrap();
    let (_src, _f, _open) = setup_unlinked_open_file(&snap_db, serial, initial_size);
    assert_eq!(snap_db.resources().unwrap().counts.maintenance_targets, 0);
    snap_db.close_database().unwrap();

    let conn = open_ro(&db_path(&snap_temp));
    assert!(
        read_tasks(&conn).is_empty(),
        "unlink of open file must not queue orphan migration"
    );
    assert_eq!(read_data_gens(&conn, serial as i64), vec![1]);
    let inodes = read_inode_gens(&conn, serial as i64);
    assert!(inodes.iter().any(|(g, _, _)| *g == 1));
    assert!(inodes
        .iter()
        .any(|(g, nlink, _)| *g == ORPHAN_DOMAIN && *nlink == 0));
    drop(conn);

    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([3; 32]).unwrap();
    let baseline = active_pages(&db);
    let (mut source, file, open) = setup_unlinked_open_file(&db, serial, initial_size);
    let mut expect = file.expect.clone();
    let mut settled_peak = None;

    for round in 0..12_u64 {
        let offset = 128 + (round % 3) * 4096;
        let data = pattern(320, round as u8 + 5);
        let end = (offset as usize + data.len()).max(expect.len());
        expect.resize(end, 0);
        expect[offset as usize..offset as usize + data.len()].copy_from_slice(&data);

        let current = db.source_inode(source, serial).unwrap().unwrap();
        let p = db
            .apply(
                source,
                &Changes {
                    open: Some(open),
                    inodes: vec![Inode {
                        size: expect.len() as u64,
                        ..current
                    }],
                    write: Some(PayloadWrite {
                        serial,
                        offset,
                        data: Arc::from(data),
                    }),
                    ..Changes::default()
                },
            )
            .unwrap();
        db.reply_attempted(p).unwrap();

        if round % 3 == 0 {
            expect.truncate(8192);
            let current = db.source_inode(source, serial).unwrap().unwrap();
            let p = db
                .apply(
                    source,
                    &Changes {
                        open: Some(open),
                        inodes: vec![Inode {
                            size: 8192,
                            ..current
                        }],
                        ..Changes::default()
                    },
                )
                .unwrap();
            db.reply_attempted(p).unwrap();
        }
        if round % 4 == 1 {
            let mut current = db.source_inode(source, serial).unwrap().unwrap();
            current.mode = 0o600;
            let p = db
                .apply(
                    source,
                    &Changes {
                        open: Some(open),
                        inodes: vec![current],
                        ..Changes::default()
                    },
                )
                .unwrap();
            db.reply_attempted(p).unwrap();
        }

        let seen = db.inode(serial).unwrap().unwrap();
        assert_eq!((seen.nlink, seen.size), (0, expect.len() as u64));
        assert_eq!(read_full_view(&db, open), expect, "round {round}");
        assert_eq!(db.resources().unwrap().open.generation_waits, 0);

        db.release_base_source(source).unwrap();
        let capture = db.capture().unwrap();
        if round % 2 == 0 {
            db.install(capture, [round as u8 + 40; 32]).unwrap();
        } else {
            db.resolve_failed_capture(capture).unwrap();
        }
        maintain_all(&db);
        assert_eq!(read_full_view(&db, open), expect, "after commit {round}");
        let active = active_pages(&db);
        if round == 1 {
            settled_peak = Some(active);
        }
        if let Some(peak) = settled_peak {
            assert!(
                active <= peak,
                "round {round}: active {active} > peak {peak}"
            );
        }
        source = db.acquire_base_source(round + 2).unwrap();
    }

    assert_eq!(db.resources().unwrap().open.orphan_files, 1);
    db.release_base_source(source).unwrap();
    kernel_close_open_file(&db, open).unwrap();
    maintain_all(&db);

    let end = db.resources().unwrap();
    assert_eq!(end.open.orphan_files, 0);
    assert_eq!(end.open.generation_waits, 0);
    assert_eq!(end.counts.maintenance_targets, 0);
    assert_eq!(end.counts.payload_cells, 0);
    assert_eq!(end.counts.reference_rows, 0);
    assert_eq!(end.counts.shrink_rows, 0);
    assert_eq!(
        active_pages(&db),
        baseline,
        "active pages must return to baseline"
    );

    db.close_database().unwrap();
    let conn = open_ro(&db_path(&temp));
    assert!(read_tasks(&conn).is_empty());
    assert!(read_data_gens(&conn, serial as i64).is_empty());
    assert!(read_inode_gens(&conn, serial as i64).is_empty());
}

#[test]
fn unified_sweep_covers_hidden_shrink_and_layer_removal_within_bounds() {
    let setup = |db: &Overlay| {
        db.open_workspace([4; 32]).unwrap();
        let source = db.acquire_base_source(1).unwrap();
        let mut many = File::new(db, source, 8, Vec::new());
        for cell in 0..64_u64 {
            many.write(cell * 4096, &pattern(4096, cell as u8));
        }
        many.resize(0);

        let content = noise(1 << 20, 9);
        let mut pieces = committed(db, source, &content);
        for index in 0..80_u64 {
            let at = 2 * index * 4096;
            pieces.write_claimed(
                at,
                part(&content, at + 4096, 4096),
                claims(None, &[(at, 4096, at + 4096)]),
            );
        }
        pieces.resize(10 * 4096);
        assert_eq!(rows(db, ()).0, 80);
        let pieces_serial = pieces.serial as i64;
        (
            source,
            many.inode(0),
            pieces.inode(10 * 4096),
            pieces_serial,
        )
    };

    let snap = Temp::new();
    let snap_db = snap.db();
    let (_src, _many, _pieces, pieces_serial) = setup(&snap_db);
    snap_db.close_database().unwrap();

    let conn = open_ro(&db_path(&snap));
    let tasks = read_tasks(&conn);
    assert_eq!(
        tasks.len(),
        2,
        "expected one unified SWEEP per shrunk file: {tasks:?}"
    );
    assert!(tasks.iter().all(|t| t.kind == KIND_SWEEP && t.phase == 0));
    let piece_task = tasks.iter().find(|t| t.resource == pieces_serial).unwrap();
    assert_eq!(piece_task.bound, 10 * 4096);
    let cell_task = tasks.iter().find(|t| t.resource == 8).unwrap();
    assert_eq!(cell_task.bound, 0);
    drop(conn);

    let temp = Temp::new();
    let db = temp.db();
    let (source, mut many_inode, mut pieces_inode, _pieces_serial) = setup(&db);
    let steps = maintain_all(&db);
    assert!(steps >= 3, "expected multi-step bounded sweep, got {steps}");
    let after_shrink = db.resources().unwrap().counts;
    assert_eq!(after_shrink.payload_cells, 0);
    assert_eq!(after_shrink.reference_rows, 5);
    assert_eq!(after_shrink.maintenance_targets, 0);

    many_inode.nlink = 0;
    apply_put(&db, source, many_inode, None).unwrap();
    pieces_inode.nlink = 0;
    apply_put(&db, source, pieces_inode, None).unwrap();
    db.release_base_source(source).unwrap();
    db.close_database().unwrap();

    let conn = open_ro(&db_path(&temp));
    let remove_tasks = read_tasks(&conn);
    assert!(!remove_tasks.is_empty());
    assert!(
        remove_tasks
            .iter()
            .all(|t| t.kind == KIND_SWEEP && t.phase >= 3),
        "expected unified layer-remove SWEEP tasks: {remove_tasks:?}"
    );
    drop(conn);

    let run = Temp::new();
    let run_db = run.db();
    let (source, mut many_inode, mut pieces_inode, _) = setup(&run_db);
    maintain_all(&run_db);
    many_inode.nlink = 0;
    apply_put(&run_db, source, many_inode, None).unwrap();
    pieces_inode.nlink = 0;
    apply_put(&run_db, source, pieces_inode, None).unwrap();
    maintain_all(&run_db);
    let end = run_db.resources().unwrap();
    assert_eq!(end.counts.payload_cells, 0);
    assert_eq!(end.counts.reference_rows, 0);
    assert_eq!(end.counts.shrink_rows, 0);
    assert_eq!(end.counts.maintenance_targets, 0);
    assert_eq!(end.open.orphan_files, 0);
    run_db.release_base_source(source).unwrap();
}

#[test]
fn capture_and_readers_hold_the_queue_without_wake_items() {
    let hold_scenario = |db: &Overlay, seed: u8| {
        db.open_workspace([seed; 32]).unwrap();
        let source = db.acquire_base_source(1).unwrap();
        let mut file = File::new(db, source, 7, Vec::new());
        file.write(0, b"sealed bytes");
        db.release_base_source(source).unwrap();
        let capture = db.capture().unwrap();
        let reader = db.acquire_captured_reader(capture, 1).unwrap();

        let source = db.acquire_base_source(2).unwrap();
        let open = kernel_open_file(db, 1, &file.inode(12), true);
        let mut removed = file.inode(12);
        removed.nlink = 0;
        apply_put(db, source, removed, None).unwrap();
        db.release_base_source(source).unwrap();

        kernel_close_open_file(db, open).unwrap();
        assert_eq!(maintain_all(db), 0);
        assert_eq!(db.resources().unwrap().open.generation_waits, 0);
        assert_eq!(db.resources().unwrap().open.orphan_files, 0);
        assert_eq!(db.resources().unwrap().counts.payload_cells, 1);
        (capture, reader)
    };

    // Snapshot immediately after closing the handle while capture and reader await gen 1.
    let held_snap = Temp::new();
    let db = held_snap.db();
    let (_cap, _reader) = hold_scenario(&db, 11);
    db.close_database().unwrap();
    let conn = open_ro(&db_path(&held_snap));
    assert_eq!(
        read_tasks(&conn),
        [-1, 1, 2].map(|target| TaskRow {
            kind: KIND_SWEEP,
            resource: 7,
            target,
            phase: 3,
            cursor: 0,
            aux: -1,
            bound: 0
        })
    );
    assert_eq!(read_data_gens(&conn, 7), vec![1]);
    drop(conn);

    // Install enqueues retirement. Reader release needs no task of its own.
    let wake_snap = Temp::new();
    let db = wake_snap.db();
    let (capture, reader) = hold_scenario(&db, 12);
    db.install(capture, [13; 32]).unwrap();
    maintain_all(&db);
    assert_eq!(db.resources().unwrap().counts.payload_cells, 1);
    assert_eq!(
        db.read_captured(reader, 7, 0, 32).unwrap().unwrap().data,
        b"sealed bytes"
    );
    db.release_captured_reader(reader).unwrap();
    db.close_database().unwrap();
    let conn = open_ro(&db_path(&wake_snap));
    let tasks = read_tasks(&conn);
    assert_eq!(
        tasks
            .iter()
            .map(|t| (t.kind, t.resource, t.target))
            .collect::<Vec<_>>(),
        [
            (2, 0, 1),
            (KIND_SWEEP, 7, -1),
            (KIND_SWEEP, 7, 1),
            (KIND_SWEEP, 7, 2)
        ]
    );
    drop(conn);

    // Full drain for both install and failed capture, and reverse release order.
    for (seed, fail_capture) in [(14, false), (15, true)] {
        let temp = Temp::new();
        let db = temp.db();
        let (capture, reader) = hold_scenario(&db, seed);
        if fail_capture {
            db.resolve_failed_capture(capture).unwrap();
        } else {
            db.install(capture, [seed + 20; 32]).unwrap();
        }
        maintain_all(&db);
        assert_eq!(db.resources().unwrap().counts.payload_cells, 1);
        assert_eq!(
            db.read_captured(reader, 7, 0, 32).unwrap().unwrap().data,
            b"sealed bytes"
        );
        assert_eq!(db.resources().unwrap().open.generation_waits, 0);
        db.release_captured_reader(reader).unwrap();
        maintain_all(&db);
        let end = db.resources().unwrap();
        assert_eq!(
            (
                end.open.orphan_files,
                end.open.generation_waits,
                end.counts.payload_cells,
                end.counts.maintenance_targets
            ),
            (0, 0, 0, 0)
        );
    }

    let rev = Temp::new();
    let db = rev.db();
    let (capture, reader) = hold_scenario(&db, 16);
    db.release_captured_reader(reader).unwrap();
    maintain_all(&db);
    assert_eq!(db.resources().unwrap().counts.payload_cells, 1);
    db.install(capture, [17; 32]).unwrap();
    maintain_all(&db);
    let end = db.resources().unwrap();
    assert_eq!(
        (
            end.open.orphan_files,
            end.counts.payload_cells,
            end.counts.maintenance_targets
        ),
        (0, 0, 0)
    );
}

#[test]
fn disk_full_preserves_custody_and_recovers_sweep_after_space_returns() {
    const ORPHAN: u64 = 1 << 20;
    const SIZE: u64 = 8199;
    let temp = Temp::new();
    let db = Overlay::create(
        &db_path(&temp),
        ProfileConfig {
            max_pages: Some(1024),
            ..ProfileConfig::default()
        },
    )
    .unwrap();
    db.open_workspace([21; 32]).unwrap();

    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, ORPHAN, Vec::new());
    file.write(0, &pattern(SIZE as usize, 3));
    for serial in 1000..2000 {
        apply_put(&db, source, plain(serial, 0, 1), None).unwrap();
        apply_put(&db, source, plain(serial, 0, 0), None).unwrap();
    }
    db.release_base_source(source).unwrap();

    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let source = db.acquire_base_source(2).unwrap();
    file.source = source;
    let open = kernel_open_file(&db, 1, &file.inode(SIZE), true);
    apply_put(&db, source, plain(ORPHAN, SIZE, 0), None).unwrap();

    // Queue removable payload files so maintenance can later reclaim pages.
    for serial in 2000..2008 {
        let data = pattern(32_768, serial as u8);
        apply_put(&db, source, plain(serial, 32_768, 1), Some((0, data))).unwrap();
        apply_put(&db, source, plain(serial, 32_768, 0), None).unwrap();
    }
    for serial in 2100..4000 {
        apply_put(&db, source, plain(serial, 0, 1), None).unwrap();
    }
    for serial in 2100..2800 {
        apply_put(&db, source, plain(serial, 0, 0), None).unwrap();
    }

    let _filled = (0..4096_u64)
        .find(|at| {
            is_disk_full(apply_put(
                &db,
                source,
                plain(5, (at + 1) * 32_768, 1),
                Some((*at * 32_768, pattern(32_768, 7))),
            ))
        })
        .expect("page quota reached by payload");
    let _rows = (0..65_536_u64)
        .find(|at| is_disk_full(apply_put(&db, source, plain(10_000 + at, 0, 1), None)))
        .expect("page quota reached by rows");
    let _removed = (2800..4000_u64)
        .find(|serial| is_disk_full(apply_put(&db, source, plain(*serial, 0, 0), None)))
        .expect("page quota reached by cleanup row");

    let before = db.resources().unwrap();
    assert!(is_disk_full(kernel_close_open_file(&db, open)));
    let after = db.resources().unwrap();
    assert_eq!(after.counts, before.counts);
    assert_eq!(after.open, before.open);
    assert_eq!(after.open.orphan_files, 1);
    assert_eq!(after.open.generation_waits, 0);
    db.check_file(open, true).unwrap();
    assert_eq!(read_full_view(&db, open), file.expect);
    assert_eq!(
        db.read_captured(reader, ORPHAN, 0, 131_072)
            .unwrap()
            .unwrap()
            .data,
        file.expect
    );

    // Even a full disk cannot trigger a sweep behind a reader.
    assert_eq!(maintain_all(&db), 0);
    db.release_base_source(source).unwrap();
    db.install(capture, [22; 32]).unwrap();
    assert_eq!(maintain_all(&db), 0);
    assert_eq!(
        db.read_captured(reader, ORPHAN, 0, 131_072)
            .unwrap()
            .unwrap()
            .data,
        file.expect
    );
    db.release_captured_reader(reader).unwrap();
    maintain_all(&db);
    assert!(
        db.pages().unwrap().1 > 0,
        "expected freed pages after sweep"
    );
    assert_eq!(read_full_view(&db, open), file.expect);
    kernel_close_open_file(&db, open).unwrap();
    maintain_all(&db);
    let end = db.resources().unwrap();
    assert_eq!(
        (
            end.open.orphan_files,
            end.open.generation_waits,
            end.counts.maintenance_targets
        ),
        (0, 0, 0)
    );
    db.close_database().unwrap();
    let conn = open_ro(&db_path(&temp));
    assert!(read_tasks(&conn).is_empty());
    assert!(read_data_gens(&conn, ORPHAN as i64).is_empty());
    let inode_gens = read_inode_gens(&conn, ORPHAN as i64);
    assert!(
        inode_gens
            .iter()
            .all(|(g, nlink, _)| *g == 2 && *nlink == 0),
        "expected at most the active tombstone for ORPHAN, got {inode_gens:?}"
    );
}

#[test]
fn s4_generation_waits_stays_zero_and_open_requires_live_mount() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([31; 32]).unwrap();
    assert_eq!(db.resources().unwrap().open.generation_waits, 0);
    assert_eq!(db.resources().unwrap().open.values()[7], 0);

    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let other_temp = Temp::new();
    let other = other_temp.db();
    other.open_workspace([32; 32]).unwrap();
    let foreign_mount = other.create_kernel_mount_named(1, false).unwrap();

    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, 9, Vec::new());
    file.write(0, b"mount check");
    let inode = file.inode(11);
    db.release_base_source(source).unwrap();

    let lookup = db.observe_kernel_visit(mount, 1, None, Some(b"m"), |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(inode.clone()),
            value: (),
        })
    });
    assert!(lookup.result.is_ok());

    let foreign_open = db.open_kernel_visit(foreign_mount, 2, 9, true, |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(inode.clone()),
            value: (),
        })
    });
    assert!(foreign_open.result.is_err());
    assert!(foreign_open.open_candidate.is_none());

    let opened = db.open_kernel_visit(mount, 3, 9, true, |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(inode.clone()),
            value: (),
        })
    });
    assert!(opened.result.is_ok());
    let file_handle = opened.open_candidate.unwrap();
    db.kernel_forget(mount, 9, 1).unwrap();
    db.check_file(file_handle, true).unwrap();

    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let source = db.acquire_base_source(2).unwrap();
    let mut removed = inode.clone();
    removed.nlink = 0;
    apply_put(&db, source, removed, None).unwrap();
    db.release_base_source(source).unwrap();
    maintain_all(&db);
    assert_eq!(db.resources().unwrap().open.generation_waits, 0);
    assert_eq!(db.resources().unwrap().open.values()[7], 0);

    db.kernel_close_file(mount, 9, file_handle.owner_id())
        .unwrap();
    maintain_all(&db);
    assert_eq!(db.resources().unwrap().open.generation_waits, 0);
    assert_eq!(db.resources().unwrap().open.values()[7], 0);

    db.revoke_kernel_mount(mount).unwrap();
    let after_revoke = db.open_kernel_visit(mount, 4, 9, false, |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(inode.clone()),
            value: (),
        })
    });
    assert!(after_revoke.result.is_err());
    assert!(after_revoke.open_candidate.is_none());
    assert!(db.check_file(file_handle, false).is_err());

    db.install(capture, [33; 32]).unwrap();
    db.release_captured_reader(reader).unwrap();
    maintain_all(&db);
    assert_eq!(db.resources().unwrap().open.generation_waits, 0);
    assert_eq!(db.resources().unwrap().counts.maintenance_targets, 0);
}

#[test]
fn a_reader_of_an_older_generation_holds_the_entire_queue() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([45; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    File::new(&db, source, 7, Vec::new()).write(0, b"sealed bytes");
    db.release_base_source(source).unwrap();
    let first = db.capture().unwrap();
    let reader = db.acquire_captured_reader(first, 1).unwrap();
    db.install(first, [46; 32]).unwrap();

    let source = db.acquire_base_source(2).unwrap();
    let mut unrelated = File::new(&db, source, 8, Vec::new());
    for cell in 0..64_u64 {
        unrelated.write(cell * 4096, &pattern(4096, cell as u8));
    }
    unrelated.resize(0);
    db.release_base_source(source).unwrap();
    let second = db.capture().unwrap();
    let later = db.acquire_captured_reader(second, 2).unwrap();
    db.resolve_failed_capture(second).unwrap();
    db.release_captured_reader(later).unwrap();

    let held = db.resources().unwrap().counts;
    assert_eq!((held.maintenance_targets, held.ready_targets), (3, 0));
    assert_eq!(maintain_all(&db), 0);
    assert_eq!(db.resources().unwrap().counts, held);
    assert!(!db.capture_ready().unwrap());
    assert_eq!(
        db.read_captured(reader, 7, 0, 32).unwrap().unwrap().data,
        b"sealed bytes"
    );
    db.release_captured_reader(reader).unwrap();
    assert!(maintain_all(&db) > 0);
    assert!(db.capture_ready().unwrap());
    assert_eq!(db.resources().unwrap().counts.maintenance_targets, 0);
}
