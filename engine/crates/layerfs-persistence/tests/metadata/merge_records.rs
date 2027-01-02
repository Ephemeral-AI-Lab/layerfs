//! Guarded private construction records, pack spills and legacy lease cleanup.
use crate::support;
use layerfs_content::{
    EditRecordApply, EditRecordChange, EditRecordExpected, EditRecordKey, IndexedEditBacking,
};
use layerfs_persistence::{MergeRecords, MergeScratch, RESIDENT_BYTES};
use layerfs_storage::port::PersistenceError;
use std::path::Path;
use support::*;

fn key(kind: u32, n: u8) -> EditRecordKey {
    EditRecordKey { kind, key: [n; 32] }
}

fn put(n: u8, value: &[u8]) -> EditRecordChange {
    EditRecordChange {
        key: key(1, n),
        expected: EditRecordExpected::Missing,
        value: Some(value.to_vec()),
    }
}
/// The names in `directory`.
fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn default_index_grows_on_demand_past_the_former_allowance() {
    let rows = MergeRecords::memory(RESIDENT_BYTES);
    assert_eq!(rows.work().pending_allocated_bytes, 0);
    assert!(rows.remaining_bytes() > 100 << 20);
    assert_eq!(MergeRecords::memory(64).remaining_bytes(), 64);
}

#[test]
fn records_are_private_guarded_and_use_no_file() {
    let t = Temp::new("merge-records");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    assert_eq!(scratch.directory(), Some(t.path()));
    let mut a = scratch.begin(RESIDENT_BYTES);
    let mut b = scratch.begin(RESIDENT_BYTES);
    assert_eq!(
        a.apply(vec![put(1, b"one"), put(2, b"two"), put(3, b"")])
            .unwrap(),
        EditRecordApply::Applied
    );
    assert_eq!(a.get(key(1, 2)).unwrap(), Some(b"two".to_vec()));
    assert_eq!(a.get(key(1, 3)).unwrap(), Some(Vec::new()));
    assert!(a.get(key(2, 1)).unwrap().is_none());
    assert_eq!(b.get(key(1, 1)).unwrap(), None, "records are per merge");
    // A failed guard changes nothing and reports the deciding record.
    let refused = a
        .apply(vec![
            EditRecordChange {
                key: key(1, 1),
                expected: EditRecordExpected::ExactBytes(b"one".to_vec()),
                value: None,
            },
            put(2, b"again"),
        ])
        .unwrap();
    assert_eq!(
        refused,
        EditRecordApply::NotApplied {
            index: 1,
            key: key(1, 2),
            actual: Some(b"two".to_vec()),
        }
    );
    assert!(a.get(key(1, 1)).unwrap().is_some());
    assert_eq!(
        a.keys_after(1, None).unwrap(),
        vec![[1; 32], [2; 32], [3; 32]]
    );
    assert_eq!(
        a.keys_after(1, Some([1; 32])).unwrap(),
        vec![[2; 32], [3; 32]]
    );
    assert_eq!(a.keys_after(1, Some([2; 32])).unwrap(), vec![[3; 32]]);
    assert!(a.keys_after(2, None).unwrap().is_empty());
    let many: Vec<_> = (10..80).map(|n| put(n, &[n])).collect();
    assert_eq!(a.apply(many).unwrap(), EditRecordApply::Applied);
    assert_eq!(a.keys_after(1, None).unwrap().len(), 64, "one window");
    b.apply(vec![put(9, b"b")]).unwrap();
    assert!(b.keys_after(1, None).unwrap().len() == 1);
    assert!(names(t.path()).is_empty(), "resident records open no file");
}

#[test]
fn consumed_pages_return_capacity_without_losing_lookahead_or_other_kinds() {
    let mut rows = MergeRecords::memory(64 * 1024);
    for kind in [0, 1, 2] {
        for first in [0, 64, 128] {
            let page = (first..first + 64)
                .map(|n| EditRecordChange {
                    key: key(kind, n),
                    ..put(n, &[n; 16])
                })
                .collect();
            assert_eq!(rows.apply(page).unwrap(), EditRecordApply::Applied);
        }
    }
    let before = rows.remaining_bytes();
    rows.release_prefix(key(1, 80)).unwrap();
    assert!(rows.remaining_bytes() > before);
    assert_eq!(rows.get(key(1, 63)).unwrap(), None);
    assert_eq!(rows.get(key(1, 81)).unwrap(), Some(vec![81; 16]));
    rows.release_prefix(key(1, 127)).unwrap();
    assert_eq!(rows.get(key(1, 127)).unwrap(), None);
    assert_eq!(rows.keys_after(1, Some([127; 32])).unwrap()[0], [128; 32]);
    rows.release_kinds(1, 1).unwrap();
    assert!(rows.keys_after(1, None).unwrap().is_empty());
    for kind in [0, 2] {
        assert_eq!(rows.get(key(kind, 0)).unwrap(), Some(vec![0; 16]));
        assert_eq!(rows.get(key(kind, 191)).unwrap(), Some(vec![191; 16]));
    }
}

/// The spill directory's leftover names: `MergeScratch::sweep` removes the
/// spill files a killed process left between their create and their unlink,
/// and nothing else; `MergeScratch::local` removes none.
#[test]
fn a_sweep_removes_only_leftover_spill_names_and_a_scratch_none() {
    let t = Temp::new("merge-records-sweep");
    for name in [
        ".layerfs-merge-1-00-0",
        ".layerfs-mark-1-00-0",
        "overlay.sqlite",
    ] {
        std::fs::write(t.join(name), b"left").unwrap();
    }
    // A scratch removes no name: a merge of this process may be between its
    // create and its open.
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let _again = MergeScratch::local(t.path().to_path_buf());
    assert_eq!(
        names(t.path()),
        vec![
            ".layerfs-mark-1-00-0",
            ".layerfs-merge-1-00-0",
            "overlay.sqlite"
        ]
    );
    // The explicit sweep (a daemon's, as it assembles) removes spill names only.
    scratch.sweep();
    assert_eq!(
        names(t.path()),
        vec![".layerfs-mark-1-00-0", "overlay.sqlite"]
    );
}
/// #414: a Save's pack spill is a nameless file of the same container in
/// the same folder: each open is its own empty file, it answers the bytes
/// put exactly, its bytes count in the process budget until it drops, a
/// put past that budget is not taken, and it goes when dropped. No folder,
/// no spill; no room for the process budget and the floor (counting what
/// the spills hold), or a folder gone since assembly, a Save that does not
/// spill, and one with room that does; a folder that cannot be used or
/// examined, a refusal that names the pack spill.
#[test]
fn a_pack_spill_is_a_private_nameless_file_of_one_save() {
    use layerfs_persistence::internals::{
        pack_spill_bytes as spill_bytes, pack_spill_label, pack_spill_room as room,
        pack_spills_within as within,
    };
    use layerfs_storage::policy::{SPILL_FREE_FLOOR_BYTES, SPILL_PROCESS_BYTES};
    let t = Temp::new("pack-spill");
    let spills = MergeScratch::local(t.path().to_path_buf())
        .pack_spills()
        .unwrap();
    assert_eq!(spills.limit(), layerfs_storage::policy::SAVE_SPILL_BYTES);
    // First what needs no free space. A Save decides against what the whole
    // process budget may still write: no disk has room for a budget of half
    // the address space.
    let huge = within(&MergeScratch::local(t.path().to_path_buf()), usize::MAX / 2).unwrap();
    assert!(huge.open().unwrap().is_none(), "no room for the budget");
    assert!(MergeScratch::default().pack_spills().is_none());
    // A path that is there but is no folder fails the Save, naming the
    // pack spill. These folders live apart from `t`, which must hold no
    // name when the spills open.
    let paths = Temp::new("pack-spill-paths");
    let file = paths.join("file");
    std::fs::write(&file, b"").unwrap();
    let Some(spills_in_file) = MergeScratch::local(file.clone()).pack_spills() else {
        panic!("a file on a local disk passes assembly");
    };
    let Err(PersistenceError::Refused { status }) = spills_in_file.open() else {
        panic!("a spill folder that is a file refuses");
    };
    assert!(
        status.starts_with("Unavailable: the pack spill in "),
        "{status}"
    );
    // A folder that cannot be examined (a path through what is now a file:
    // ENOTDIR) fails the Save too; only a folder that is gone is "off".
    let parent = paths.join("parent");
    std::fs::create_dir_all(parent.join("sub")).unwrap();
    let under_file = MergeScratch::local(parent.join("sub"))
        .pack_spills()
        .unwrap();
    std::fs::remove_dir_all(&parent).unwrap();
    std::fs::write(&parent, b"").unwrap();
    let Err(PersistenceError::Refused { status }) = under_file.open() else {
        panic!("a spill folder that cannot be examined refuses");
    };
    assert!(
        status.starts_with("Unavailable: the pack spill in "),
        "{status}"
    );
    // Decided at open: a folder removed since assembly spills nothing.
    let gone = paths.join("gone");
    std::fs::create_dir(&gone).unwrap();
    let removed = MergeScratch::local(gone.clone()).pack_spills().unwrap();
    std::fs::remove_dir(&gone).unwrap();
    assert!(removed.open().unwrap().is_none());
    // The room is the unused budget and the floor; a spill file names
    // itself the pack spill in its refusals.
    let floor = u128::from(SPILL_FREE_FLOOR_BYTES);
    assert_eq!(room(0, 4 << 30) - room(300 << 20, 4 << 30), 300 << 20);
    assert_eq!(room(4 << 30, 4 << 30), floor);
    assert_eq!(room(0, 4 << 30), (4u128 << 30) + floor);
    assert_eq!(pack_spill_label(t.path()).unwrap(), "pack spill");
    // The decision keeps the floor: a budget the disk has free, less half
    // a GiB, leaves too little beyond it.
    let free = || {
        let disk = nix::sys::statvfs::statvfs(t.path()).unwrap();
        u128::from(disk.blocks_available()) * u128::from(disk.fragment_size())
    };
    if free() > 1 << 30 {
        let short = (free() - (512 << 20)) as usize;
        let floored = within(&MergeScratch::local(t.path().to_path_buf()), short).unwrap();
        assert!(floored.open().unwrap().is_none(), "the floor is kept free");
    } else {
        eprintln!("NOT_RUN: the floor check needs 1 GiB free");
    }
    // A Save spills only when the disk has the unused process budget and
    // the floor free; deciding not to with that much free is a failure.
    let Some(mut a) = spills.open().unwrap() else {
        let free = free();
        let room =
            (SPILL_PROCESS_BYTES - spill_bytes()) as u128 + u128::from(SPILL_FREE_FLOOR_BYTES);
        assert!(
            free < room,
            "decided not to spill with {free} free, room {room}"
        );
        eprintln!("NOT_RUN: {free} bytes free, under the {room} a Save needs to spill");
        return;
    };
    let mut b = spills.open().unwrap().unwrap();
    assert!(names(t.path()).is_empty(), "spill files have no name");
    let before = spill_bytes();
    let body: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
    assert!(a.put(7, &body).unwrap());
    assert!(a.put(-1, b"").unwrap());
    assert!(spill_bytes() >= before + body.len());
    assert_eq!(a.get(7).unwrap(), Some(body));
    assert_eq!(a.get(-1).unwrap(), Some(Vec::new()));
    assert_eq!(a.get(8).unwrap(), None);
    assert_eq!(b.get(7).unwrap(), None, "one file per Save");
    drop((a, b));
    assert!(names(t.path()).is_empty());
    assert_eq!(
        spill_bytes(),
        before,
        "a dropped spill gives its budget back"
    );
    // The process budget, charged in file bytes: two packs of 200,000
    // bytes fit in 405,000 by their bytes, not by what their pages take, so
    // the second is not taken, and that is no error.
    let small = within(
        &MergeScratch::local(t.path().to_path_buf()),
        before + 405_000,
    )
    .unwrap();
    let mut c = small.open().unwrap().unwrap();
    let body = vec![3u8; 200_000];
    assert!(c.put(1, &body).unwrap());
    assert!(!c.put(2, &body).unwrap(), "past the process budget");
    assert_eq!(c.get(1).unwrap(), Some(body));
    assert_eq!(c.get(2).unwrap(), None);
    drop(c);
    assert_eq!(spill_bytes(), before);
    // The room a Save needs counts what the spills hold: with 64 MiB held, a budget that
    // leaves 32 MiB too little when nothing is held leaves enough.
    let mut held = spills.open().unwrap().unwrap();
    let pack = vec![5u8; 16 << 20];
    for id in 0..4 {
        assert!(held.put(id, &pack).unwrap());
    }
    let free_then = free();
    let budget = (free_then - u128::from(SPILL_FREE_FLOOR_BYTES)) as usize + (32 << 20);
    let counted = within(&MergeScratch::local(t.path().to_path_buf()), budget).unwrap();
    let decided = counted.open().unwrap();
    if free().abs_diff(free_then) > 32 << 20 {
        eprintln!("NOT_RUN: free space moved by more than 32 MiB during the held-bytes check");
    } else {
        assert!(decided.is_some(), "held bytes leave room for the rest");
    }
    drop((decided, held));
    assert_eq!(spill_bytes(), before);
}

/// A writable open of a SQLite Store removes the merge records an older
/// build's merge left in the Store file once their owner is idle past the
/// lease (`MERGE_LEASE`), and keeps a live owner's. No merge of this build
/// writes those tables, but rows an older process left must not block
/// compaction until the next format step drops the tables.
#[test]
fn a_writable_open_removes_only_idle_merge_rows_an_older_build_left() {
    let t = Temp::new("merge-records-lease");
    let path = t.join("db");
    drop(create(&path));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute(
        "INSERT INTO merge_operation(operation,token,touched) \
         VALUES(1,randomblob(16),0),(2,randomblob(16),?1)",
        [now],
    )
    .unwrap();
    sql.execute_batch(
        "INSERT INTO merge_record(operation,kind,key,value) VALUES \
         (1,7,zeroblob(32),X'01'),(1,8,zeroblob(32),X'02'),(2,7,zeroblob(32),X'03')",
    )
    .unwrap();
    drop(sql);
    let owners = || {
        let sql = rusqlite::Connection::open(&path).unwrap();
        let column = |query: &str| -> Vec<i64> {
            let mut statement = sql.prepare(query).unwrap();
            let rows = statement.query_map([], |row| row.get(0)).unwrap();
            rows.map(Result::unwrap).collect()
        };
        (
            column("SELECT operation FROM merge_operation ORDER BY operation"),
            column("SELECT operation FROM merge_record ORDER BY operation"),
        )
    };
    assert_eq!(owners(), (vec![1, 2], vec![1, 1, 2]));
    drop(
        layerfs_persistence::SqliteHandles::open_writable(
            layerfs_persistence::PersistenceConfig::sqlite(&path)
                .with_sqlite_profile(layerfs_persistence::SqlitePersistenceProfile::Normal),
            BINDING,
            [71; 32],
        )
        .expect("open writable"),
    );
    assert_eq!(
        owners(),
        (vec![2], vec![2]),
        "only the idle owner and its records are gone"
    );
}

#[test]
fn full_serial_pages_charge_only_their_packed_payload_and_index() {
    let mut records = MergeRecords::memory(1 << 20);
    let page = |widths: [usize; 64]| {
        (0..64)
            .map(|n| {
                let mut entry = put(n, &vec![n; widths[n as usize]]);
                entry.key.key[..31].fill(0);
                entry
            })
            .collect()
    };
    let charge = |records: &mut MergeRecords, width| {
        assert_eq!(
            records.apply(page(width)).unwrap(),
            EditRecordApply::Applied
        );
        let used = records.work().pending_allocated_bytes;
        records.release_kinds(1, 1).unwrap();
        assert_eq!(records.remaining_bytes(), 1 << 20);
        used
    };
    let index = charge(&mut records, [0; 64]);
    for width in [8, 17, 81, 511, 512] {
        assert_eq!(charge(&mut records, [width; 64]), index + 64 * width as u64);
    }
    let mut mixed = [81; 64];
    mixed[62] = 82;
    assert_eq!(charge(&mut records, mixed), index + 64 * 81 + 1);
}

#[test]
fn a_split_returns_the_left_pages_unused_half() {
    let released = |width: usize| {
        let mut records = MergeRecords::memory(1 << 20);
        let entry = |n| put(n, &vec![n; width]);
        let full = (0..64).map(|n| entry(2 * n)).collect();
        assert_eq!(records.apply(full).unwrap(), EditRecordApply::Applied);
        // Insert in the right half. The left page stays at 32 entries.
        records.apply(vec![entry(65)]).unwrap();
        let before = records.remaining_bytes();
        records.release_prefix(key(1, 62)).unwrap();
        assert_eq!(records.get(key(1, 62)).unwrap(), None);
        assert_eq!(records.get(key(1, 64)).unwrap(), Some(vec![64; width]));
        assert_eq!(records.get(key(1, 65)).unwrap(), Some(vec![65; width]));
        records.remaining_bytes() - before
    };
    let index = released(0);
    for width in [17, 81] {
        assert_eq!(released(width), index + 32 * width);
    }
}

#[test]
fn capacity_is_terminal_and_scopes_release_their_charge() {
    let mut empty = MergeRecords::memory(0);
    assert_eq!(empty.apply(vec![]).unwrap(), EditRecordApply::Applied);
    assert!(empty.apply(vec![put(1, b"")]).is_err());
    assert!(
        matches!(empty.failure(),Some(PersistenceError::Refused{status}) if status.starts_with("Capacity: "))
    );
    let cause = empty.failure().cloned();
    assert!(empty.get(key(1, 1)).is_err());
    assert!(empty.entries_after(1, None).is_err());
    assert!(empty.release_kinds(1, 1).is_err());
    assert_eq!(empty.failure().cloned(), cause);
    let mut records = MergeRecords::memory(96 * 1024);
    for kind in 0..=2 {
        let mut ch = put(1, &vec![11; 24 * 1024]);
        ch.key.kind = kind;
        assert_eq!(records.apply(vec![ch]).unwrap(), EditRecordApply::Applied);
    }
    let left = records.remaining_bytes();
    records.release_kinds(0, 1).unwrap();
    assert!(records.remaining_bytes() >= left + 48 * 1024);
    assert_eq!(records.get(key(2, 1)).unwrap(), Some(vec![11; 24 * 1024]));
    records.release_kinds(2, u32::MAX).unwrap();
    assert_eq!(records.remaining_bytes(), 96 * 1024);
    assert_eq!(records.work().pending_allocated_bytes, 0);
    assert!(records.work().peak_allocated_bytes >= 72 * 1024);
    assert!(records
        .apply(vec![EditRecordChange {
            key: key(3, 2),
            ..put(2, b"ok")
        }])
        .is_ok());
}
#[test]
fn exceeding_capacity_mid_batch_exposes_no_partial_index() {
    let mut r = MergeRecords::memory(16 * 1024);
    let mut ch = put(1, b"first");
    ch.key.kind = 8;
    let mut big = put(2, &vec![0; 16 * 1024]);
    big.key.kind = 8;
    assert!(r.apply(vec![ch, big]).is_err());
    assert!(r.keys_after(8, None).is_err());
    assert_eq!(r.work().pending_allocated_bytes, 0);
}

#[test]
fn consuming_a_sealed_chunk_refunds_the_last_slot() {
    let mut records = MergeRecords::memory(70 * 1024);
    records.apply(vec![put(1, &vec![42; 65536])]).unwrap();
    assert_eq!(records.take(key(1, 1)).unwrap(), Some(vec![42; 65536]));
    assert_eq!(records.take(key(1, 1)).unwrap(), None);
    assert_eq!(records.remaining_bytes(), 70 * 1024);
    assert_eq!(
        records.entries_after(1, None).unwrap(),
        Some((Vec::new(), true))
    );
}

#[test]
fn serial_rows_expand_for_wide_keys_and_keep_full_order_through_a_split() {
    let mut r = MergeRecords::memory(8192);
    let serial = |n| {
        let mut k = key(1, 0);
        k.key[31] = n;
        k
    };
    let put_at = |k| EditRecordChange {
        key: k,
        ..put(0, b"")
    };
    r.apply((0..64).map(|i| put_at(serial(2 * i))).collect())
        .unwrap();
    assert!(r.work().pending_allocated_bytes < 1024);
    assert_eq!(r.take(serial(126)).unwrap(), Some(vec![]));
    let mut wide = serial(1);
    wide.key[23] = 1;
    r.apply(vec![put_at(wide)]).unwrap();
    r.apply(vec![put_at(serial(1))]).unwrap();
    assert_eq!(r.get(serial(1)).unwrap(), Some(vec![]));
    assert_eq!(
        r.keys_after(1, Some(serial(122).key)).unwrap(),
        vec![serial(124).key, wide.key]
    );
    assert_eq!(r.take(wide).unwrap(), Some(vec![]));
    assert_eq!(r.get(serial(1)).unwrap(), Some(vec![]));
    r.release_kinds(1, 1).unwrap();
    assert_eq!(r.remaining_bytes(), 8192);
}
