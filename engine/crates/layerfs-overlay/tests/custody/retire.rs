//! A retired generation leaves table by table in key order, one page a step.
//! A small one goes in one step. Rows that an orphan still reads stay for its
//! own release, and other generations keep theirs.
use crate::orphans::{kernel_lookup_file, maintain, plain, put, unlink_with_lookup};
use crate::support::fixture::Temp;
use layerfs_overlay::*;

const DIRECTORY: u64 = 50;

/// A new file bound at `name` in [`DIRECTORY`], then `size` bytes written.
fn named(db: &Overlay, source: BaseSource, serial: u64, name: String, size: usize) {
    let mut directory = plain(DIRECTORY, 0, 1);
    (directory.kind, directory.mode) = (InodeKind::Directory, 0o755);
    let publication = db
        .apply(
            source,
            &Changes {
                created: Some(serial),
                inodes: vec![directory, plain(serial, 0, 1)],
                directory_entries: vec![DirectoryEntryChange {
                    parent: DIRECTORY,
                    name: name.into_bytes(),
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
    let bytes = vec![serial as u8; size];
    put(db, source, plain(serial, size as u64, 1), Some((0, bytes))).unwrap();
}
/// Payload, name, inode and digest rows, and queue items.
fn left(db: &Overlay) -> [u64; 5] {
    let now = db.resources().unwrap().counts;
    [
        now.payload_cells,
        now.directory_entry_rows,
        now.inode_rows,
        now.digest_rows,
        now.maintenance_targets,
    ]
}
fn commit(db: &Overlay, root: u8) {
    let capture = db.capture().unwrap();
    db.install(capture, [root; 32]).unwrap();
}

#[test]
fn a_small_generation_is_retired_in_one_step() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([1; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    for serial in 100..105 {
        named(&db, source, serial, format!("f{serial}"), 10);
    }
    db.release_base_source(source).unwrap();
    assert_eq!(left(&db)[..3], [5, 5, 6]);
    // As a Commit does it: the reader of the sealed rows lets go last.
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    db.install(capture, [2; 32]).unwrap();
    db.release_captured_reader(reader).unwrap();
    let step = db.maintain(MaintenanceCursor::default()).unwrap().unwrap();
    assert_eq!((step.work.rows, step.work.done), (16, true));
    // Its one item was ready, so no wake-up was queued.
    assert_eq!(left(&db), [0; 5]);
    assert_eq!(db.maintain(step.cursor).unwrap(), None);
    // A step while the reader holds the generation parks the retirement, and
    // the reader's release wakes it.
    let source = db.acquire_base_source(1).unwrap();
    named(&db, source, 105, "g".into(), 10);
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 2).unwrap();
    db.install(capture, [3; 32]).unwrap();
    maintain(&db);
    assert_eq!(left(&db), [1, 1, 2, 0, 1]);
    db.release_captured_reader(reader).unwrap();
    maintain(&db);
    assert_eq!(left(&db), [0; 5]);
    db.close().unwrap();
}

/// The tables share one page: a step never drops more than 14 cells or 64
/// rows, and the next one goes on in the table where the page ended.
#[test]
fn a_large_generation_is_retired_a_page_at_a_time() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([3; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    for serial in 100..200 {
        named(&db, source, serial, format!("{serial:0>200}"), 10);
    }
    db.release_base_source(source).unwrap();
    commit(&db, 4);
    let mut cursor = MaintenanceCursor::default();
    let mut before = left(&db);
    assert_eq!(before[..3], [100, 100, 101]);
    while before[..3] != [0; 3] {
        let step = db.maintain(cursor).unwrap().unwrap();
        let now = left(&db);
        let gone: Vec<u64> = (0..3).map(|table| before[table] - now[table]).collect();
        assert!(gone[0] <= 14 && gone.iter().sum::<u64>() <= 64, "{gone:?}");
        let rows = gone.iter().sum::<u64>();
        assert!(rows == 0 || rows == step.work.rows, "{gone:?}");
        (cursor, before) = (step.cursor, now);
    }
    maintain(&db);
    assert_eq!(left(&db), [0; 5]);
    db.close().unwrap();
}

#[test]
fn rows_an_orphan_reads_part_the_page_and_stay_for_its_release() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([5; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    // More files that orphans read than one page holds, among as many others.
    let read = |serial: u64| serial % 2 == 0 || (140..220).contains(&serial);
    for serial in 100..300 {
        put(&db, source, plain(serial, 5, 1), Some((0, vec![7; 5]))).unwrap();
        if read(serial) {
            kernel_lookup_file(&db, mount, serial, 5);
            unlink_with_lookup(&db, source, serial, 5);
        }
    }
    db.release_base_source(source).unwrap();
    commit(&db, 6);
    maintain(&db);
    let held = (100..300).filter(|serial| read(*serial)).count() as u64;
    assert_eq!(left(&db), [held, 0, held, 0, 0]);
    for serial in (100..300).filter(|serial| read(*serial)) {
        db.kernel_forget(mount, serial, 1).unwrap();
    }
    maintain(&db);
    assert_eq!(left(&db), [0; 5]);
    db.close().unwrap();
}

#[test]
fn a_later_generation_keeps_its_rows_between_the_retired_ones() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([7; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    for serial in [100, 300] {
        named(
            &db,
            source,
            serial,
            format!("old{serial}"),
            DIGEST_FLOOR as usize,
        );
    }
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let source = db.acquire_base_source(1).unwrap();
    named(&db, source, 200, "new".into(), DIGEST_FLOOR as usize);
    db.release_base_source(source).unwrap();
    assert_eq!(left(&db)[1..4], [3, 5, 3]);
    db.install(capture, [8; 32]).unwrap();
    maintain(&db);
    // The new file, its name, its directory's row and its digest.
    let runs = DIGEST_FLOOR / RUN_BYTES as u64;
    assert_eq!(left(&db), [runs, 1, 2, 1, 0]);
    commit(&db, 9);
    maintain(&db);
    assert_eq!(left(&db), [0; 5]);
    db.close().unwrap();
}
