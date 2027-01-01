//! What the overlay keeps beside an inode row (its whole-content digest and
//! the file a rename put it in place of) leaves with that row: repeated
//! Commits and their cleanup leave none, and a row a later Commit still
//! reads stays. Public engine API only.
use crate::support::fixture as payload_support;
use layerfs_overlay::*;
use payload_support::{kernel_close_open_file, kernel_open_file, Temp};
use std::sync::Arc;

const DIRECTORY: u64 = 50;
/// A file the immutable base holds: it has no row until a job writes one.
const BASE: u64 = 60;
/// The shortest content a digest is kept for.
const BYTES: &[u8] = &[7; DIGEST_FLOOR as usize];

fn node(serial: u64, kind: InodeKind, size: u64, nlink: u64) -> Inode {
    Inode {
        serial,
        kind,
        mode: if kind == InodeKind::Directory {
            0o755
        } else {
            0o644
        },
        mtime_seconds: 11,
        mtime_nanoseconds: 13,
        nlink,
        size,
        inherited_cutoff: 0,
        born: 0,
        entries: u64::from(kind == InodeKind::Directory),
    }
}
fn directory() -> Inode {
    node(DIRECTORY, InodeKind::Directory, 0, 1)
}
fn file(serial: u64, size: u64) -> Inode {
    node(serial, InodeKind::File, size, 1)
}
fn bound(name: &str, serial: u64) -> DirectoryEntryChange {
    DirectoryEntryChange {
        parent: DIRECTORY,
        name: name.into(),
        binding: Binding::Bound {
            serial,
            inherited: false,
        },
    }
}
fn apply(db: &Overlay, changes: Changes) {
    let base = db.acquire_base_source(1).unwrap();
    let publication = db.apply(base, &changes).unwrap();
    db.reply_attempted(publication).unwrap();
    db.release_base_source(base).unwrap();
}
/// A fresh file holding [`BYTES`], appended from offset 0.
fn put(db: &Overlay, serial: u64, name: &str) {
    apply(
        db,
        Changes {
            created: Some(serial),
            inodes: vec![directory(), file(serial, 0)],
            directory_entries: vec![bound(name, serial)],
            ..Changes::default()
        },
    );
    apply(
        db,
        Changes {
            inodes: vec![file(serial, BYTES.len() as u64)],
            write: Some(PayloadWrite {
                serial,
                offset: 0,
                data: Arc::from(BYTES),
            }),
            ..Changes::default()
        },
    );
}
/// `moved`, bound at `from`, takes the name of `replaced` at `to`.
fn rename_over(db: &Overlay, moved: u64, from: &str, replaced: u64, to: &str) {
    apply(
        db,
        Changes {
            inodes: vec![directory(), node(replaced, InodeKind::File, 0, 0)],
            directory_entries: vec![
                DirectoryEntryChange {
                    parent: DIRECTORY,
                    name: from.into(),
                    binding: Binding::Removed { inherited: false },
                },
                bound(to, moved),
            ],
            predecessor: Some((moved, replaced)),
            ..Changes::default()
        },
    );
}
fn maintain(db: &Overlay) {
    let mut cursor = MaintenanceCursor::default();
    for _ in 0..2000 {
        let Some(step) = db.maintain(cursor).unwrap() else {
            return;
        };
        cursor = step.cursor;
    }
    panic!("maintenance deadline");
}
/// The digest and the predecessor a captured file offers its construction.
fn offered(db: &Overlay, capture: Capture, serial: u64) -> (Option<[u8; 32]>, Option<u64>) {
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let digest = db.captured_digests(reader, &[serial]).unwrap()[0].map(|row| row.digest);
    let predecessor = db.captured_predecessors(reader, &[serial]).unwrap()[0];
    db.release_captured_reader(reader).unwrap();
    (digest, predecessor)
}
/// Inode, digest and predecessor rows now.
fn rows(db: &Overlay) -> (u64, u64, u64) {
    let counts = db.resources().unwrap().counts;
    (
        counts.inode_rows,
        counts.digest_rows,
        counts.predecessor_rows,
    )
}
fn opened(root: u8) -> (Temp, Overlay) {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([root; 32]).unwrap();
    (temp, db)
}
fn digest() -> Option<[u8; 32]> {
    Some(*blake3::hash(BYTES).as_bytes())
}

#[test]
fn the_predecessors_of_a_page_are_answered_with_one_statement_over_their_serials() {
    let (_temp, db) = opened(223);
    // Every file but each fifth is put in place of a base file by a rename.
    let files = 10_000..11_500_u64;
    let replaced = |serial: u64| (serial % 5 != 0).then_some(serial - 9_000);
    for serial in files.clone() {
        apply(
            &db,
            Changes {
                created: Some(serial),
                inodes: vec![directory(), file(serial, 0)],
                directory_entries: vec![bound(&format!("n{serial}"), serial)],
                ..Changes::default()
            },
        );
        if let Some(base) = replaced(serial) {
            let (from, to) = (format!("n{serial}"), format!("b{base}"));
            rename_over(&db, serial, &from, base, &to);
        }
    }
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    // Between the first and the last file asked for lie 819 records, or all
    // 1,200: more than one page of them.
    for (step, statements) in [(1, 1), (2, 2), (64, 2)] {
        let asked: Vec<u64> = files.clone().step_by(step).take(PAGE_ROWS).collect();
        let before = db.diagnostics();
        let answer = db.captured_predecessors(reader, &asked).unwrap();
        let work = db.diagnostics().since(&before);
        let expected: Vec<_> = asked.iter().map(|serial| replaced(*serial)).collect();
        assert_eq!(answer, expected, "each {step}. file");
        let executed = work.statements[StatementKind::Capture as usize].executions;
        assert_eq!(executed, statements, "each {step}. file");
    }
    assert!(db.captured_predecessors(reader, &[]).unwrap().is_empty());
    assert!(matches!(
        db.captured_predecessors(reader, &[10_002, 10_001]),
        Err(OverlayError::Invalid("captured predecessor window"))
    ));
    db.release_captured_reader(reader).unwrap();
}

#[test]
fn repeated_commits_and_cleanup_leave_no_digest_or_predecessor() {
    let (_temp, db) = opened(221);
    let mut current = BASE;
    for round in 0..8_u8 {
        let next = 100 + u64::from(round);
        put(&db, next, "next");
        rename_over(&db, next, "next", current, "f");
        let capture = db.capture().unwrap();
        assert_eq!(offered(&db, capture, next), (digest(), Some(current)));
        db.install(capture, [round; 32]).unwrap();
        maintain(&db);
        assert_eq!(rows(&db), (0, 0, 0), "round {round}");
        current = next;
    }
}

/// As many new files as are followed at once: the digest of a file put before
/// them is a row now.
fn follow_others(db: &Overlay) {
    for serial in 1_000..1_000 + FOLLOWED_FILES as u64 {
        put(db, serial, &format!("other{serial}"));
    }
}

#[test]
fn a_later_generation_row_keeps_its_digest_until_it_is_retired() {
    let (_temp, db) = opened(222);
    put(&db, 100, "f");
    follow_others(&db);
    let first = db.capture().unwrap();
    // A mode change in the next generation moves the digest to its own row.
    let mut changed = file(100, BYTES.len() as u64);
    changed.mode = 0o600;
    apply(
        &db,
        Changes {
            inodes: vec![changed],
            ..Changes::default()
        },
    );
    db.install(first, [1; 32]).unwrap();
    // The first generation's rows leave; the later row's digest stays.
    maintain(&db);
    assert_eq!(rows(&db), (1, 1, 0));
    let second = db.capture().unwrap();
    assert_eq!(offered(&db, second, 100).0, digest());
    db.install(second, [2; 32]).unwrap();
    maintain(&db);
    assert_eq!(rows(&db), (0, 0, 0));
}

#[test]
fn a_failed_capture_keeps_the_predecessor_the_next_capture_reads() {
    let (_temp, db) = opened(223);
    put(&db, 100, "next");
    rename_over(&db, 100, "next", BASE, "f");
    let first = db.capture().unwrap();
    db.resolve_failed_capture(first).unwrap();
    // The fold writes the active row before it deletes the captured one.
    maintain(&db);
    let second = db.capture().unwrap();
    assert_eq!(offered(&db, second, 100).1, Some(BASE));
    db.install(second, [2; 32]).unwrap();
    maintain(&db);
    assert_eq!(rows(&db), (0, 0, 0));
}

#[test]
fn an_unlinked_open_file_leaves_no_digest_after_its_last_close() {
    let (_temp, db) = opened(224);
    put(&db, 100, "f");
    follow_others(&db);
    assert_eq!(rows(&db).1, 1);
    let source = db.acquire_base_source(2).unwrap();
    let open = kernel_open_file(&db, 1, &file(100, BYTES.len() as u64), true);
    let publication = db
        .apply(
            source,
            &Changes {
                inodes: vec![node(100, InodeKind::File, BYTES.len() as u64, 0)],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(publication).unwrap();
    db.release_base_source(source).unwrap();
    kernel_close_open_file(&db, open).unwrap();
    // The tombstone in the active generation stays until a Commit retires it.
    let capture = db.capture().unwrap();
    db.install(capture, [3; 32]).unwrap();
    maintain(&db);
    assert_eq!(rows(&db), (0, 0, 0));
}

#[test]
fn a_moved_file_with_no_row_records_no_predecessor() {
    let (_temp, db) = opened(225);
    // A committed file renamed over another writes no row of its own, so no
    // Commit would ask for it and nothing would ever delete a record of it.
    rename_over(&db, 100, "a", BASE, "b");
    assert_eq!(rows(&db).2, 0);
}
