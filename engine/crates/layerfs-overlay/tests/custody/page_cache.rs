//! SQLite's pages leave memory once a Commit's rows are reclaimed
//! (`namespace/touched.rs`). Whether they are still held shows in what this
//! thread reads from the overlay file.
#![cfg(target_os = "linux")]
use crate::empty_overlay::{drained, put};
use crate::support::fixture::Temp;
use layerfs_overlay::*;
use std::ops::Range;

/// Bytes this thread's read calls returned so far.
fn bytes_read() -> u64 {
    let io = std::fs::read_to_string("/proc/thread-self/io").unwrap();
    let line = io.lines().find_map(|line| line.strip_prefix("rchar: "));
    line.unwrap().parse().unwrap()
}
/// Creates and reads one file for each serial. Returns the whole pages read
/// meanwhile: one look at /proc is far shorter than a page.
fn files(db: &Overlay, owner: u64, serials: Range<u64>) -> u64 {
    let before = bytes_read();
    let source = db.acquire_base_source(owner).unwrap();
    for serial in serials {
        put(db, source, 1, serial);
        let row = db.source_inode(source, serial).unwrap();
        assert_eq!(row.unwrap().serial, serial);
    }
    db.release_base_source(source).unwrap();
    (bytes_read() - before) / 4096
}
fn has_row(db: &Overlay, serial: u64) -> bool {
    db.inode(serial).unwrap().is_some()
}

#[test]
fn a_commits_pages_leave_memory_with_its_rows_and_once() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([11; 32]).unwrap();
    files(&db, 1, 100..400);
    for turn in 1..4 {
        let first = 1000 * turn;
        assert_eq!(files(&db, first, first..first + 20), 0, "rows hold them");
        let capture = db.capture().unwrap();
        db.install(capture, [turn as u8; 32]).unwrap();
        drained(&db);
        assert!(!db.overlay_write_seen() && !has_row(&db, first));
        let read = files(&db, first + 1, first + 20..first + 21);
        assert!(read > 2, "given back: {read} pages read again");
        drained(&db);
        assert_eq!(files(&db, first + 2, first + 21..first + 40), 0, "once");
        assert!((first + 20..first + 40).all(|serial| has_row(&db, serial)));
    }
    db.close().unwrap();
}

/// A Workspace that writes while a Commit's rows are reclaimed keeps its
/// pages, for newer rows are on them. They leave after its next Commit.
#[test]
fn pages_stay_in_memory_while_newer_rows_are_on_them() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([12; 32]).unwrap();
    files(&db, 1, 100..400);
    let capture = db.capture().unwrap();
    files(&db, 400, 400..401);
    db.install(capture, [1; 32]).unwrap();
    let (mut cursor, mut next) = (MaintenanceCursor::default(), 401);
    while let Some(step) = db.maintain(cursor).unwrap() {
        cursor = step.cursor;
        files(&db, next, next..next + 1);
        next += 1;
    }
    assert!(next > 403, "{} steps", next - 401);
    assert_eq!(files(&db, next, next..next + 1), 0, "still held");
    assert!((400..=next).all(|serial| has_row(&db, serial)));
    assert!((100..400).all(|serial| !has_row(&db, serial)));
    let capture = db.capture().unwrap();
    db.install(capture, [2; 32]).unwrap();
    drained(&db);
    let read = files(&db, next + 1, next + 1..next + 2);
    assert!(read > 2, "given back: {read} pages read again");
    db.close().unwrap();
}
