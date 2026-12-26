//! Questions about several captured files with one statement: which of them have
//! content of their own, and the bytes of small ones, each given whole, byte for
//! byte, or left to its captured runs. Files of every history, sealed by a first
//! or a later capture, with changes made after it.
use crate::support::fixture as payload_support;
use layerfs_overlay::*;
use payload_support::*;

const CELL: u64 = CELL_BYTES as u64;
const LIMIT: u64 = READ_WINDOW as u64;

/// One change of a file below 40,000 bytes. True for a write that leaves it one
/// run of rows of its own bytes: at its end, or over all of it.
fn change(file: &mut File<'_>, content: &[u8], random: &mut Random) -> bool {
    let size = file.expect.len() as u64;
    match random.next(9) {
        0 => file.resize(random.next(12_000)),
        1 => file.resize(0),
        2 => {
            let from = CELL * random.next(4);
            let length = CELL * (1 + random.next(3));
            let offset = CELL * random.next(5);
            let bytes = part(content, from, length);
            file.write_claimed(offset, bytes, claims(None, &[(offset, length, from)]));
        }
        3 => file.write(random.next(20_000), &noise(700, random.next(1_000))),
        4 if size > 1 => {
            let at = random.next(size);
            let length = 1 + random.next(size - at);
            file.write(at, &noise(length as usize, random.next(1_000)));
        }
        _ if size < 30_000 => {
            let length = 1 + random.next(9_000);
            file.write(size, &noise(length as usize, random.next(1_000)));
            return true;
        }
        _ => {}
    }
    false
}

#[test]
fn files_of_any_history_are_given_whole_or_left_out() {
    let (mut given, mut left, mut inherited) = (0, 0, 0);
    for seed in 1..=80 {
        let temp = Temp::new();
        let db = temp.db();
        db.open_workspace([31; 32]).unwrap();
        let mut random = Random(seed);
        let content = noise(40_000, seed);
        // Some captures are not the first, and some follow one that failed: a
        // file of theirs may have two layers, so none is given.
        let case = random.next(6);
        let layered = case == 1;
        match case {
            0 => {
                let capture = db.capture().unwrap();
                db.install(capture, [32; 32]).unwrap();
            }
            1 => {
                let capture = db.capture().unwrap();
                db.resolve_failed_capture(capture).unwrap();
                let mut cursor = MaintenanceCursor::default();
                while let Some(step) = db.maintain(cursor).unwrap() {
                    cursor = step.cursor;
                }
            }
            _ => {}
        }
        let source = db.acquire_base_source(1).unwrap();
        let mut files = Vec::new();
        for at in 0..40 {
            let base = match random.next(5) {
                0 => noise(1 + random.next(9_000) as usize, at),
                _ => Vec::new(),
            };
            // Only written on at its end, from nothing.
            let mut plain = base.is_empty();
            let mut file = File::new(&db, source, 100 + 3 * at + random.next(3), base);
            file.sources.push((ROOT, content.clone()));
            if !file.base.is_empty() && random.next(2) == 0 {
                // Only cut, or a new row over the bytes it had.
                file.resize(file.base.len() as u64 - random.next(2) * random.next(200));
                files.push((file, false));
                continue;
            }
            for _ in 0..1 + random.next(3) {
                plain &= change(&mut file, &content, &mut random);
            }
            if file.touched {
                files.push((file, plain));
            }
        }
        let capture = db.capture().unwrap();
        let sealed: Vec<(u64, Vec<u8>, bool)> = files
            .iter()
            .map(|(file, plain)| (file.serial, file.expect.clone(), *plain))
            .collect();
        let bases: Vec<Vec<u8>> = files.iter().map(|(file, _)| file.base.clone()).collect();
        for (file, _) in &mut files {
            if random.next(3) == 0 {
                change(file, &content, &mut random);
            }
        }
        db.release_base_source(source).unwrap();
        let reader = db.acquire_captured_reader(capture, 2).unwrap();
        let serials: Vec<u64> = sealed.iter().map(|(serial, _, _)| *serial).collect();
        let written = db.captured_written_files(reader, &serials).unwrap();
        assert_eq!(written.is_none(), layered);
        for (at, own) in written.into_iter().flatten().enumerate() {
            let (serial, bytes, plain) = &sealed[at];
            // What it does not hold is the lower view's; a file with bytes from
            // nothing holds them.
            if !own {
                assert!(bases[at].starts_with(bytes), "seed {seed}, file {serial}");
                inherited += 1;
            }
            assert!(
                own || !plain || bytes.is_empty(),
                "seed {seed}, file {serial}"
            );
        }
        let mut rest = &sealed[..];
        while !rest.is_empty() {
            // A group may pass over files that nobody asks for.
            let mut group = Vec::new();
            let mut taken = 0;
            for (serial, bytes, plain) in rest {
                let size = bytes.len() as u64;
                let bytes_so_far: u64 = group.iter().map(|(_, size, _, _)| *size).sum();
                if group.len() == 16 || bytes_so_far + size > LIMIT {
                    break;
                }
                taken += 1;
                if random.next(8) != 0 {
                    group.push((*serial, size, bytes, *plain));
                }
            }
            rest = &rest[taken..];
            let asked: Vec<(u64, u64)> = group.iter().map(|file| (file.0, file.1)).collect();
            let answer = db.captured_small_files(reader, &asked).unwrap();
            assert_eq!(answer.len(), group.len());
            for ((serial, size, bytes, plain), found) in group.into_iter().zip(answer) {
                match found {
                    Some(found) => {
                        assert!(!layered);
                        assert_eq!(&found, bytes, "seed {seed}, file {serial}");
                        given += 1;
                    }
                    None => left += 1,
                }
                // Asked for alone, a plain file is always given.
                let alone = db.captured_small_files(reader, &[(serial, size)]).unwrap();
                match &alone[0] {
                    Some(found) => assert_eq!(found, bytes, "seed {seed}, file {serial}"),
                    None => assert!(!plain || layered || size == 0, "file {serial} is plain"),
                }
            }
        }
        db.release_captured_reader(reader).unwrap();
    }
    assert!(given > 700 && left > 700, "{given} given, {left} left");
    assert!(inherited > 100, "{inherited} without content of their own");
}

#[test]
fn a_page_of_files_is_asked_with_one_statement_which_of_them_were_written() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([34; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    // Every file gets a row; of four one is written and one grows.
    for serial in 1..=70 {
        let mut file = File::new(&db, source, serial, noise(5_000, serial));
        match serial % 4 {
            0 => file.write(4_999, b"x"),
            1 => file.resize(5_001),
            2 => file.resize(4_000),
            _ => file.resize(5_000),
        }
    }
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 2).unwrap();
    let serials: Vec<u64> = (1..=64).collect();
    let before = db.diagnostics();
    let written = db
        .captured_written_files(reader, &serials)
        .unwrap()
        .unwrap();
    let work = db.diagnostics().since(&before);
    let statements = &work.statements[StatementKind::Capture as usize];
    assert_eq!((statements.executions, statements.fullscan_steps), (1, 0));
    assert_eq!(statements.sorts, 0);
    for (serial, own) in serials.iter().zip(&written) {
        assert_eq!(*own, serial % 4 < 2, "file {serial}");
    }
    // A file behind the statement's 64 rows and one without a row count as
    // written: whoever asks reads them.
    let far = db.captured_written_files(reader, &[2, 3, 70, 99]).unwrap();
    assert_eq!(far, Some(vec![false, false, true, true]));
    assert_eq!(
        db.captured_written_files(reader, &[]).unwrap(),
        Some(vec![])
    );
    let many: Vec<u64> = (1..=65).collect();
    for refused in [&[2_u64, 1][..], &[1, 1], &many] {
        assert!(matches!(
            db.captured_written_files(reader, refused),
            Err(OverlayError::Invalid("captured written files"))
        ));
    }
    db.release_captured_reader(reader).unwrap();
    assert!(matches!(
        db.captured_written_files(reader, &serials),
        Err(OverlayError::Stale)
    ));
}

#[test]
fn a_statement_ends_after_its_rows_and_a_file_it_did_not_finish_is_left_out() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([33; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut asked = Vec::new();
    for serial in 1..=70 {
        let mut file = File::new(&db, source, serial, Vec::new());
        file.write(0, &noise(50 + serial as usize, serial));
        asked.push((serial, 50 + serial));
    }
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 2).unwrap();
    let before = db.diagnostics();
    let answer = db.captured_small_files(reader, &asked).unwrap();
    let work = db.diagnostics().since(&before);
    let payload = &work.statements[StatementKind::Payload as usize];
    assert_eq!((payload.executions, payload.fullscan_steps), (1, 0));
    assert_eq!(payload.sorts, 0);
    // One row a file: 64 of them are seen, and the row that ends the job.
    for (at, found) in answer.iter().enumerate() {
        let (serial, size) = asked[at];
        let bytes = noise(size as usize, serial);
        assert_eq!(found.as_ref(), (at < 64).then_some(&bytes), "file {serial}");
    }
    // A wrong size, a file that is not there and an unwritten one are left out.
    let odd = [(1, 50), (70, 120), (71, 9)];
    let answer = db.captured_small_files(reader, &odd).unwrap();
    assert_eq!(answer, [None, None, None]);
    assert!(db.captured_small_files(reader, &[]).unwrap().is_empty());

    let refused = |files: &[(u64, u64)]| {
        matches!(
            db.captured_small_files(reader, files),
            Err(OverlayError::Invalid("captured small files"))
        )
    };
    assert!(refused(&[(2, 52), (1, 51)]) && refused(&[(1, 51), (1, 51)]));
    assert!(refused(&[(1, LIMIT), (2, 1)]) && refused(&[(1, u64::MAX), (2, 1)]));
    let many: Vec<(u64, u64)> = (1..=PAGE_ROWS as u64 + 1).map(|at| (at, 1)).collect();
    assert!(refused(&many));
    db.release_captured_reader(reader).unwrap();
    assert!(matches!(
        db.captured_small_files(reader, &asked),
        Err(OverlayError::Stale)
    ));
}
