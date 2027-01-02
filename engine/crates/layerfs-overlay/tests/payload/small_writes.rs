//! Rows of one cell through every way a small write can meet them: bytes
//! that start a cell, go on from its row, lie inside it or behind a gap;
//! written by kernel visits, whose job knows the length the file had, and by
//! plain jobs, which do not.
use crate::support::fixture as payload_support;
use layerfs_overlay::*;
use payload_support::*;
use std::sync::Arc;

const CELL: u64 = CELL_BYTES as u64;

/// One write or size change as a kernel request publishes it: the job reads
/// the file's row before it decides.
fn request(file: &mut File<'_>, mount: KernelMount, size: u64, write: Option<(u64, &[u8])>) {
    file.expect.resize(size as usize, 0);
    if let Some((offset, data)) = write {
        file.expect[offset as usize..][..data.len()].copy_from_slice(data);
    }
    let changes = Changes {
        inodes: vec![file.inode(size)],
        write: write.map(|(offset, data)| PayloadWrite {
            serial: file.serial,
            offset,
            data: Arc::from(data),
        }),
        ..Changes::default()
    };
    let applied = file
        .db
        .mutate_kernel_visit(mount, 1, file.serial, None, |rows, _| {
            rows.inode(file.serial)?;
            Ok(Some((changes, KernelEffect::None)))
        })
        .unwrap()
        .unwrap();
    file.db.reply_attempted(applied.publication).unwrap();
    file.touched = true;
}
/// The same job as a kernel request or as a plain one.
fn put(file: &mut File<'_>, mount: Option<KernelMount>, offset: u64, data: &[u8]) {
    let size = (file.expect.len() as u64).max(offset + data.len() as u64);
    match mount {
        Some(mount) => request(file, mount, size, Some((offset, data))),
        None => file.write(offset, data),
    }
}
fn cut(file: &mut File<'_>, mount: Option<KernelMount>, size: u64) {
    match mount {
        Some(mount) => request(file, mount, size, None),
        None => file.resize(size),
    }
}
/// The kernel's lookup reference under which a file's requests run.
fn referenced(file: &File<'_>, mount: KernelMount) {
    let seen = file
        .db
        .observe_kernel_visit(mount, 1, None, Some(b"f"), |_, _| {
            Ok(KernelDecision::Finished {
                inode: Some(file.inode(file.expect.len() as u64)),
                value: (),
            })
        });
    assert!(seen.result.is_ok());
}
fn maintain(db: &Overlay) {
    let mut cursor = MaintenanceCursor::default();
    while let Some(step) = db.maintain(cursor).unwrap() {
        cursor = step.cursor;
    }
}
/// The bytes a Commit reads of the file right after its capture.
fn sealed_bytes(file: &File<'_>, reader: CapturedReader) {
    let mut at = 0;
    while at < file.expect.len() {
        let length = (file.expect.len() - at).min(READ_WINDOW);
        let read = file
            .db
            .read_captured(reader, file.serial, at as u64, length as u32)
            .unwrap();
        // A file without a row is its committed one.
        let Some(read) = read else {
            assert!(!file.touched);
            return;
        };
        assert_eq!(read.size, file.expect.len() as u64);
        let bytes = file.compose(&read, &file.base);
        assert!(bytes == file.expect[at..at + length], "sealed at {at}");
        at += length;
    }
}
/// A few small changes of a file of at most a few cells, each one checked.
fn change(file: &mut File<'_>, mount: KernelMount, random: &mut Random, steps: u64, seed: u64) {
    for step in 0..steps {
        let size = file.expect.len() as u64;
        let mount = (random.next(4) != 0).then_some(mount);
        let bytes = |length: u64| noise(length as usize, seed + step);
        let short = 1 + random.next(300);
        match random.next(12) {
            // Appends: inside the last cell, over its end, over several.
            0..=3 => put(file, mount, size, &bytes(short)),
            4 => put(file, mount, size, &bytes(1 + random.next(9_000))),
            // Overwrites inside the file and over its end.
            5 | 6 if size != 0 => put(file, mount, random.next(size), &bytes(short)),
            7 if size >= CELL => {
                let cell = random.next(size / CELL) * CELL;
                put(file, mount, cell, &bytes(CELL));
            }
            // Bytes behind a gap, in the same cell or a later one.
            8 => put(file, mount, size + random.next(5_000), &bytes(short)),
            9 => {
                let to = random.next(size + 1) * random.next(2);
                cut(file, mount, to);
            }
            10 => cut(file, mount, size + random.next(3_000)),
            _ if size > 5 * CELL => cut(file, mount, 0),
            _ => put(file, mount, 0, &bytes(short)),
        }
        file.check();
    }
}

#[test]
fn small_writes_of_every_kind_match_a_reference_model() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([21; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let mut source = db.acquire_base_source(1).unwrap();
    let mut random = Random(5);
    let mut inherited = File::new(&db, source, 2, noise(9_001, 1));
    let mut created = File::new(&db, source, 3, Vec::new());
    for file in [&inherited, &created] {
        referenced(file, mount);
    }
    for round in 0..8_u64 {
        for file in [&mut inherited, &mut created] {
            change(file, mount, &mut random, 160, round * 1_000);
        }
        // Seal the generation: the next one starts without a row.
        db.release_base_source(source).unwrap();
        let capture = db.capture().unwrap();
        let sealed = [inherited.expect.clone(), created.expect.clone()];
        let reader = db.acquire_captured_reader(capture, 1).unwrap();
        for file in [&inherited, &created] {
            sealed_bytes(file, reader);
        }
        source = db.acquire_base_source(100 + round).unwrap();
        for file in [&mut inherited, &mut created] {
            file.source = source;
            change(file, mount, &mut random, 40, round * 1_000 + 500);
        }
        db.release_captured_reader(reader).unwrap();
        db.release_base_source(source).unwrap();
        if round % 2 == 0 {
            db.resolve_failed_capture(capture).unwrap();
        } else {
            db.install(capture, [round as u8 + 30; 32]).unwrap();
            for (file, sealed) in [&mut inherited, &mut created].into_iter().zip(sealed) {
                file.base = sealed;
            }
        }
        maintain(&db);
        source = db.acquire_base_source(200 + round).unwrap();
        for file in [&mut inherited, &mut created] {
            file.source = source;
            file.check();
        }
    }
}

/// Payload statements one job runs.
fn payload(db: &Overlay, job: impl FnOnce()) -> u64 {
    let before = db.diagnostics();
    job();
    let ran = db.diagnostics().since(&before);
    ran.statements[StatementKind::Payload as usize].executions
}

/// #413 change 6: a whole 256 KiB append into a fresh file is one multi-row
/// payload statement, not one per 32 KiB slot, and its bytes read back.
#[test]
fn a_256_kib_append_is_one_payload_statement() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([24; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let data = noise(WRITE_WINDOW, 17);
    let mut file = File::new(&db, source, 3, Vec::new());
    referenced(&file, mount);
    assert_eq!(payload(&db, || put(&mut file, Some(mount), 0, &data)), 1);
    file.check();
}

#[test]
fn a_small_write_reads_no_row_its_layer_cannot_hold() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([22; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let before = db.payload_work();
    // The first write of a file, of any alignment, is its row alone.
    let mut created = File::new(&db, source, 3, Vec::new());
    let mut edited = File::new(&db, source, 2, noise(9_001, 1));
    for file in [&created, &edited] {
        referenced(file, mount);
    }
    assert_eq!(
        payload(&db, || put(&mut created, Some(mount), 0, &noise(1_000, 2))),
        1
    );
    assert_eq!(
        payload(&db, || put(&mut edited, Some(mount), 0, b"0123456789")),
        1
    );
    // So is a new cell at the end of a file.
    cut(&mut created, Some(mount), 2 * CELL);
    let tail = noise(700, 3);
    assert_eq!(
        payload(&db, || put(&mut created, Some(mount), 2 * CELL, &tail)),
        1
    );
    // None of them built the window of a masked cell.
    let work = db.payload_work();
    assert_eq!(work.cell_zeroed_bytes, before.cell_zeroed_bytes);
    assert_eq!(work.cell_copy_bytes, before.cell_copy_bytes);
    created.check();
    edited.check();
}

#[test]
fn a_page_changed_inside_a_file_is_one_read_of_one_row() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([23; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, 3, Vec::new());
    referenced(&file, mount);
    // Eight rows of one cell in one slot, then a row of a whole slot.
    for cell in 0..8 {
        put(
            &mut file,
            Some(mount),
            cell * CELL,
            &noise(CELL_BYTES, cell),
        );
    }
    put(&mut file, Some(mount), 8 * CELL, &noise(RUN_BYTES, 9));
    for (offset, length) in [
        (7 * CELL, CELL_BYTES),
        (7 * CELL + 100, 200),
        (12 * CELL, CELL_BYTES),
        (12 * CELL + 100, 200),
    ] {
        let (rows, copied) = (db.diagnostics(), db.payload_work().cell_copy_bytes);
        put(&mut file, Some(mount), offset, &noise(length, offset));
        // One statement, which returns no byte: the bytes go in place.
        let ran = db.diagnostics().since(&rows).statements[StatementKind::Payload as usize];
        let seen = (ran.executions, ran.returned_blob_bytes, ran.rows_changed);
        assert_eq!(seen, (1, 0, 0), "{length} bytes at {offset}");
        assert_eq!(db.payload_work().cell_copy_bytes, copied);
        file.check();
    }
}

#[test]
fn bytes_appended_inside_the_last_cell_are_one_statement() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([24; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, 3, Vec::new());
    referenced(&file, mount);
    put(&mut file, Some(mount), 0, &noise(2 * CELL_BYTES + 100, 1));
    // Every byte value, a zero among them, and up to the last byte of the cell.
    for (at, length) in [(100, 1), (101, 299), (400, CELL_BYTES - 400)] {
        let data: Vec<u8> = (0..length).map(|byte| byte as u8).collect();
        let ran = payload(&db, || put(&mut file, Some(mount), 2 * CELL + at, &data));
        assert_eq!(ran, 1, "{length} bytes at {at}");
        file.check();
    }
    let counts = db.resources().unwrap().counts;
    assert_eq!((counts.payload_cells, counts.payload_bytes), (2, 3 * CELL));
    // Behind a hole and after a shrink that left a step the row is read.
    cut(&mut file, Some(mount), 3 * CELL + 50);
    assert_eq!(
        payload(&db, || put(&mut file, Some(mount), 3 * CELL + 50, b"x")),
        3
    );
    file.check();
    assert_eq!(
        payload(&db, || put(&mut file, Some(mount), 3 * CELL + 51, b"y")),
        3
    );
    file.check();
    // The tail of a committed file is inherited: its row keeps a mask.
    let mut edited = File::new(&db, source, 2, noise(9_001, 1));
    referenced(&edited, mount);
    for byte in 0..3 {
        put(&mut edited, Some(mount), 9_001 + byte, &[7]);
        edited.check();
    }
}

/// Emptied and written again, a small file keeps its row in place: the row
/// is one zero byte while the file is empty, and nothing ever reads it as
/// more than the zero a hole is.
#[test]
fn a_small_file_cut_to_nothing_keeps_the_row_its_next_bytes_replace() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([25; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let stored = || {
        let counts = db.resources().unwrap().counts;
        (counts.payload_cells, counts.payload_bytes)
    };
    let mut file = File::new(&db, source, 3, Vec::new());
    referenced(&file, mount);
    for (size, cuts, rows) in [
        (1_000, 1, 1),
        (CELL_BYTES, 1, 1),
        (CELL_BYTES + 1, 2, 2),
        (RUN_BYTES, 2, 1),
        (14 * CELL_BYTES, 2, 2),
    ] {
        put(&mut file, Some(mount), 0, &noise(size, 4));
        assert_eq!(stored(), (rows, size as u64));
        let ran = payload(&db, || cut(&mut file, Some(mount), 0));
        assert_eq!(ran, cuts, "{size} bytes are cut to nothing");
        file.check();
        assert_eq!(stored(), (1, 1), "{size} bytes");
        assert!(db.resources().unwrap().counts.maintenance_targets == 0);
        // The file grows without a write: every byte is a hole's zero.
        cut(&mut file, Some(mount), 3 * CELL + 9);
        file.check();
        cut(&mut file, Some(mount), 0);
        put(&mut file, Some(mount), 700, b"behind a hole");
        file.check();
        cut(&mut file, Some(mount), 0);
        let ran = payload(&db, || put(&mut file, Some(mount), 0, b"in place"));
        assert_eq!((ran, stored()), (1, (1, 8)), "after {size} bytes");
        file.check();
        cut(&mut file, Some(mount), 0);
    }
    // A committed file has no row yet: there is nothing to cut.
    let mut edited = File::new(&db, source, 2, noise(300_001, 1));
    referenced(&edited, mount);
    assert_eq!(payload(&db, || cut(&mut edited, Some(mount), 5_000)), 0);
    edited.check();
    // Inside its last cell a file has no row past the cut to look for.
    put(&mut edited, Some(mount), 5_000, &noise(3_000, 2));
    edited.check();
    assert_eq!(payload(&db, || cut(&mut edited, Some(mount), 7_990)), 2);
    edited.check();
    assert_eq!(payload(&db, || cut(&mut edited, Some(mount), 0)), 2);
    edited.check();
}

/// A cell with holes takes its written bytes and their mask bits, wherever
/// they begin and end in a byte of the mask, and loses its mask when the
/// last hole is filled.
#[test]
fn bytes_beside_a_gap_join_the_mask_of_their_row() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([26; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut edited = File::new(&db, source, 2, noise(3 * CELL_BYTES + 77, 1));
    referenced(&edited, mount);
    let stored = |cells: u64| {
        let counts = db.resources().unwrap().counts;
        assert_eq!(counts.payload_cells, cells);
        counts.payload_bytes
    };
    let before = db.payload_work().cell_zeroed_bytes;
    // One byte, inside a mask byte, over several, on their edges.
    for (at, length, bytes) in [
        (1_003, 1, 1_004 + 126),
        (1_010, 5, 1_015 + 127),
        (1_017, 30, 1_047 + 131),
        (1_048, 16, 1_064 + 133),
        (9, 6, 1_064 + 133),
        (4_095, 1, 4_096 + 512),
    ] {
        put(&mut edited, Some(mount), at, &noise(length, at));
        edited.check();
        assert_eq!(stored(1), bytes, "{length} bytes at {at}");
    }
    // Every byte is written: the row is dense.
    for (at, length) in [(0, 2_000), (1_999, 2_096), (4_000, 96)] {
        put(&mut edited, Some(mount), at, &noise(length, at + 1));
        edited.check();
    }
    assert_eq!(stored(1), CELL);
    // The inherited tail of the file, its last byte and the bytes after it.
    for (at, length) in [(3 * CELL + 76, 1), (3 * CELL + 77, 100), (3 * CELL, 8)] {
        put(&mut edited, Some(mount), at, &noise(length, at));
        edited.check();
    }
    assert_eq!(stored(2), CELL + 177 + 23);
    assert_eq!(db.payload_work().cell_zeroed_bytes, before);
}

/// The rows of a long window go in one statement with their bytes bound,
/// wherever it begins and ends and whatever the file held before.
#[test]
fn a_long_window_stores_its_rows_in_one_statement() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([27; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, 3, Vec::new());
    referenced(&file, mount);
    let bound = |job: &mut dyn FnMut()| {
        let before = db.diagnostics();
        job();
        let ran = db.diagnostics().since(&before).statements[StatementKind::Payload as usize];
        (ran.executions, ran.bound_bytes)
    };
    let window = noise(4 * RUN_BYTES, 1);
    let seen = bound(&mut || put(&mut file, Some(mount), 0, &window));
    assert_eq!(
        seen,
        (1, 24 + 4 * (16 + RUN_BYTES as u64)),
        "one rows statement, the keys and their bytes bound"
    );
    file.check();
    // Over them, in place; then cut to nothing and written again: the first
    // row replaces the one that stayed.
    put(&mut file, Some(mount), 0, &noise(4 * RUN_BYTES, 2));
    file.check();
    cut(&mut file, Some(mount), 9_000);
    cut(&mut file, Some(mount), 0);
    put(&mut file, Some(mount), 0, &window);
    file.check();
    // Windows that begin and end inside a cell and a slot, over rows of
    // every kind and past the end.
    let mut random = Random(9);
    for step in 0..60 {
        let size = file.expect.len() as u64;
        let mount = (random.next(3) != 0).then_some(mount);
        let small = 1 + random.next(6_000);
        put(
            &mut file,
            mount,
            random.next(size + 1),
            &noise(small as usize, step),
        );
        let length = 2 * RUN_BYTES as u64 + random.next(100_000);
        let at = random.next(size + 40_000);
        put(&mut file, mount, at, &noise(length as usize, 100 + step));
        file.check();
        if step % 9 == 8 {
            let to = random.next(30_000) * random.next(2);
            cut(&mut file, mount, to);
            file.check();
        }
    }
    maintain(&db);
    file.check();
}

/// Written again after it was cut to nothing, a file keeps the entries of
/// its rows: a stale row takes the new bytes where it starts, and only rows
/// that start elsewhere in the new one go.
#[test]
fn a_file_written_again_takes_over_the_rows_it_lost() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([28; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, 3, Vec::new());
    referenced(&file, mount);
    let window = 4 * RUN_BYTES;
    // The rows of the first bytes, and what writing them again runs: the
    // shapes, the one step and each row; one delete where rows only one of
    // the two layouts has are in the way.
    for (piece, statements) in [(window, 6), (RUN_BYTES, 6), (CELL_BYTES, 6 + 4)] {
        for at in (0..window).step_by(piece) {
            let bytes = noise(piece, at as u64);
            put(&mut file, Some(mount), at as u64, &bytes);
        }
        assert_eq!(
            db.resources().unwrap().counts.payload_cells,
            (window / piece.min(RUN_BYTES)) as u64
        );
        cut(&mut file, Some(mount), 0);
        file.check();
        let ran = payload(&db, || {
            put(&mut file, Some(mount), 0, &noise(window, 77));
        });
        assert_eq!(ran, statements, "over rows of {piece} bytes");
        file.check();
        assert_eq!(db.resources().unwrap().counts.payload_cells, 4);
        // Nothing of the rows taken over is stale to the cleanup.
        maintain(&db);
        assert_eq!(db.resources().unwrap().counts.payload_cells, 4);
        file.check();
        cut(&mut file, Some(mount), 0);
        maintain(&db);
        assert_eq!(db.resources().unwrap().counts.payload_cells, 0);
    }
    // A shorter file, other lengths and holes over what the longer one left.
    for (length, at) in [
        (100_000, 0),
        (70_000, 40_000),
        (33_000, 5),
        (90_000, 32_768),
        (4_096, 28_672),
        (131_072, 1),
    ] {
        for part in (0..3 * window as u64).step_by(window) {
            put(&mut file, Some(mount), part, &noise(window, at + part));
        }
        cut(&mut file, Some(mount), 0);
        put(&mut file, Some(mount), at, &noise(length, at + 1));
        file.check();
        cut(&mut file, Some(mount), 3 * window as u64);
        file.check();
        maintain(&db);
        file.check();
    }
}

/// The cleanup of a cut file goes from its end down while the file is written
/// again from its start: they meet once, and what the writer took over is
/// passed many rows at a time.
#[test]
fn a_file_written_again_meets_the_cleanup_once() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([29; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, 3, Vec::new());
    referenced(&file, mount);
    let window = 4 * RUN_BYTES;
    let write = |file: &mut File<'_>, index: usize, seed: u64| {
        let at = (index * window) as u64;
        put(file, Some(mount), at, &noise(window, seed + at));
    };
    (0..16).for_each(|index| write(&mut file, index, 1));
    let mut cursor = MaintenanceCursor::default();
    let mut step = || match db.maintain(cursor).unwrap() {
        Some(step) => {
            cursor = step.cursor;
            Some(step.work.rows)
        }
        None => None,
    };
    while step().is_some() {}
    // One step after each write, as the reclaim thread gets them.
    cut(&mut file, Some(mount), 0);
    let (mut steps, mut looked) = (0, 0);
    for index in 0..16 {
        write(&mut file, index, 2);
        if let Some(rows) = step() {
            (steps, looked) = (steps + 1, looked + rows);
        }
        file.check();
    }
    while let Some(rows) = step() {
        (steps, looked) = (steps + 1, looked + rows);
    }
    file.check();
    assert_eq!(db.resources().unwrap().counts.payload_cells, 64);
    // Two of the 64 rows a step from the end, and in the middle one look at
    // what the writer has written.
    assert!(steps <= 13 && looked <= 64, "{steps} steps, {looked} rows");
    // A second cut starts from the end again, wherever the first cleanup is.
    for (kept, first) in [(5, 3), (0, 9), (9, 0)] {
        cut(&mut file, Some(mount), (kept * window + 100) as u64);
        (0..3).for_each(|_| {
            step();
        });
        write(&mut file, first, 3);
        cut(&mut file, Some(mount), (2 * window) as u64);
        (0..12).for_each(|index| write(&mut file, index, 4));
        step();
        file.check();
        cut(&mut file, Some(mount), (7 * window) as u64);
        while step().is_some() {}
        file.check();
        assert_eq!(db.resources().unwrap().counts.payload_cells, 28);
        (0..16).for_each(|index| write(&mut file, index, 5));
        file.check();
    }
}
