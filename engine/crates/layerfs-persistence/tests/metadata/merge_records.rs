//! #355: merge build records, kept by the merging process. Each merge sees
//! only its own records and guarded batches apply whole or not at all.
//! Records stay resident up to `RESIDENT_BYTES` (#364) and touch no file;
//! past it they move to a private, nameless SQLite file of that one merge
//! in the spill directory, behind a bounded write-back buffer, and go with
//! the merge. A spilled merge answers exactly as a resident one.
use crate::support;
use layerfs_content::{
    EditRecordApply, EditRecordChange, EditRecordExpected, EditRecordKey, IndexedEditBacking,
};
use layerfs_persistence::{MergeRecords, MergeScratch, BUFFER_BYTES, RESIDENT_BYTES};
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

/// Batches of 64 KiB values past `RESIDENT_BYTES`, then a key window: the
/// merge's records are then all in its spill file.
fn spill_to_file(records: &mut MergeRecords, kind: u32) -> u8 {
    let big = vec![7; BUFFER_BYTES / 4];
    let count = (RESIDENT_BYTES / big.len() + 1) as u8;
    for n in 0..count {
        let change = EditRecordChange {
            key: key(kind, n),
            expected: EditRecordExpected::Missing,
            value: Some(big.clone()),
        };
        records.apply(vec![change]).unwrap();
    }
    records.keys_after(kind, None).unwrap();
    count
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
fn records_are_private_guarded_and_spill_to_a_nameless_file() {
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
    // Past the resident bytes every record goes to the spill file at once
    // (one flush), and the key window flushes the record after it (two);
    // then a batch flushes once the buffer is full, without a key window.
    let mut c = scratch.begin(RESIDENT_BYTES);
    spill_to_file(&mut c, 1);
    let spilled = c.work();
    assert_eq!((spilled.spills, spilled.flushes), (1, 2), "{spilled:?}");
    assert!(
        spilled.spill_peak_bytes >= RESIDENT_BYTES as u64,
        "{spilled:?}"
    );
    assert!(names(t.path()).is_empty(), "the spill file has no name");
    let big = vec![9; BUFFER_BYTES / 4];
    for n in 0..4 {
        c.apply(vec![put(200 + n, &big)]).unwrap();
    }
    assert_eq!(c.work().flushes, 3, "a full buffer flushes");
    assert_eq!(
        c.get_many(&[key(1, 200), key(1, 250)]).unwrap(),
        vec![Some(big), None]
    );
    assert_eq!(c.keys_after(1, Some([199; 32])).unwrap().len(), 4);
    let file = c.end();
    assert!(file.reads > 0 && file.spills == 1, "{file:?}");
    assert!(a.failure().is_none());
    let work = a.end();
    assert!(
        work.reads == 0 && work.spills == 0 && work.flushes == 0 && work.spill_ns == 0,
        "a resident merge reads no statement and opens no file: {work:?}"
    );
    b.end();
    assert!(names(t.path()).is_empty());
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

/// The child of the kill test: spills, says so, then waits to be killed.
#[test]
fn spill_child() {
    let Some(directory) = std::env::var_os("LAYERFS_MERGE_SPILL_CHILD") else {
        return;
    };
    let scratch = MergeScratch::local(directory.into());
    let mut records = scratch.begin(RESIDENT_BYTES);
    spill_to_file(&mut records, 1);
    assert_eq!(records.work().spills, 1);
    println!("MERGE_SPILLED");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    let mut byte = [0];
    std::io::Read::read_exact(&mut std::io::stdin(), &mut byte).unwrap();
    drop(records);
}

/// A process killed mid-merge leaves nothing in the spill directory.
#[test]
fn a_killed_merge_leaves_no_file() {
    use std::io::BufRead;
    let t = Temp::new("merge-records-kill");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "merge_records::spill_child", "--nocapture"])
        .env("LAYERFS_MERGE_SPILL_CHILD", t.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            output.read_line(&mut line).unwrap() > 0,
            "the child ended before it spilled"
        );
        if line.contains("MERGE_SPILLED") {
            break;
        }
    }
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(names(t.path()).is_empty(), "{:?}", names(t.path()));
}

/// Every answer of one record call, for comparing two merges and a model.
#[derive(Debug, PartialEq)]
enum Answer {
    Apply(EditRecordApply),
    Values(Vec<Option<Vec<u8>>>),
    Contains(bool),
    Keys(Vec<[u8; 32]>),
}

/// One step of a mixed sequence over kind 1: puts, guarded replacements and
/// deletions, refused guards, reads and key windows.
fn step(records: &mut MergeRecords, n: u32) -> Answer {
    let k = (n.wrapping_mul(37) % 150) as u8;
    let value = vec![(n % 251) as u8; (n % 97) as usize];
    match n % 7 {
        0 | 1 => Answer::Apply(records.apply(vec![put(k, &value)]).unwrap()),
        2 => {
            let current = records.get(key(1, k)).unwrap();
            let expected = match current {
                Some(bytes) => EditRecordExpected::ExactBytes(bytes),
                None => EditRecordExpected::Missing,
            };
            let value = (n % 3 != 0).then_some(value);
            Answer::Apply(
                records
                    .apply(vec![EditRecordChange {
                        key: key(1, k),
                        expected,
                        value,
                    }])
                    .unwrap(),
            )
        }
        // A guard that is wrong whenever the record exists.
        3 => Answer::Apply(
            records
                .apply(vec![
                    EditRecordChange {
                        key: key(1, k),
                        expected: EditRecordExpected::ExactBytes(b"never".to_vec()),
                        value: None,
                    },
                    put(k + 1, b"x"),
                ])
                .unwrap(),
        ),
        4 => Answer::Values(
            records
                .get_many(&[key(1, k), key(1, k / 2), key(1, 255)])
                .unwrap(),
        ),
        5 => Answer::Contains(records.get(key(1, k)).unwrap().is_some()),
        _ => Answer::Keys(if n % 2 == 0 {
            records.keys_after(1, Some([k; 32])).unwrap()
        } else {
            records.keys_after(1, None).unwrap()
        }),
    }
}

/// The records of kind 1 at the end, read as whole key windows.
fn all(records: &mut MergeRecords) -> Vec<([u8; 32], Option<Vec<u8>>)> {
    let (mut out, mut after) = (Vec::new(), None);
    loop {
        let page = records.keys_after(1, after).unwrap();
        if page.is_empty() {
            return out;
        }
        after = page.last().copied();
        for k in page {
            out.push((k, records.get(EditRecordKey { kind: 1, key: k }).unwrap()));
        }
    }
}

#[test]
fn a_merge_past_the_resident_bound_answers_as_a_resident_one() {
    let t = Temp::new("merge-records-spill");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let mut resident = scratch.begin(RESIDENT_BYTES);
    let mut backed = scratch.begin(RESIDENT_BYTES);
    // Past RESIDENT_BYTES on another kind: every later call of `backed`
    // reads and writes its spill file; `resident` stays in memory.
    spill_to_file(&mut backed, 9);
    for n in 0..3_000 {
        let (a, b) = (step(&mut resident, n), step(&mut backed, n));
        assert_eq!(a, b, "step {n}");
    }
    let (a, b) = (all(&mut resident), all(&mut backed));
    assert!(!a.is_empty());
    assert_eq!(a, b);
    let (a, b) = (resident.end(), backed.end());
    assert_eq!(
        (a.reads, a.spills),
        (0, 0),
        "the resident merge read no row"
    );
    assert!(
        b.reads > 0 && b.flushes > 0 && b.spills == 1,
        "the backed merge used its file: {b:?}"
    );
    assert!(names(t.path()).is_empty());
}

/// Different kinds share the resident budget. A replacement charges only
/// its growth, and the first byte reaching the limit opens the spill file.
#[test]
fn co_resident_kinds_spill_at_the_exact_byte_limit() {
    let t = Temp::new("merge-records-limit");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let mut records = scratch.begin(RESIDENT_BYTES);
    // The backing charges 48 bytes per key in addition to the payload.
    let step = 64 * 1024;
    let payload = vec![7; step - 48];
    for n in 1..RESIDENT_BYTES / step {
        let change = put(u8::try_from(n).unwrap(), &payload);
        let applied = records.apply(vec![change]).unwrap();
        assert_eq!(applied, EditRecordApply::Applied);
    }
    let other = key(2, 1);
    let mut expected = EditRecordExpected::Missing;
    for len in payload.len() - 1..=payload.len() + 1 {
        let value = vec![8; len];
        let change = EditRecordChange {
            key: other,
            expected,
            value: Some(value.clone()),
        };
        let applied = records.apply(vec![change]).unwrap();
        assert_eq!(applied, EditRecordApply::Applied);
        assert_eq!(records.work().spills, u64::from(len >= payload.len()));
        assert_eq!(records.get(other).unwrap().as_ref(), Some(&value));
        expected = EditRecordExpected::ExactBytes(value);
    }
    assert_eq!(records.get(key(1, 1)).unwrap(), Some(payload));
    assert_eq!(records.end().spills, 1);
    assert!(names(t.path()).is_empty());
}

/// A key of `kind` numbered `n`, in key order.
fn wide(kind: u32, n: u32) -> EditRecordKey {
    let mut key = [0; 32];
    key[..4].copy_from_slice(&n.to_be_bytes());
    EditRecordKey { kind, key }
}

/// Every spill statement reads the `(kind, key)` index: a spilled merge that
/// ran point reads, both key windows, puts and deletes counts no full-scan
/// step, no sort and no automatic index, at two sizes (a scan would count
/// at least one step per row, and grow with the merge).
#[test]
fn every_spill_statement_reads_the_key_index() {
    let t = Temp::new("merge-records-plan");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    for size in [2_000u32, 40_000] {
        let mut records = scratch.begin(RESIDENT_BYTES);
        spill_to_file(&mut records, 9);
        for start in (0..size).step_by(500) {
            let changes = (start..(start + 500).min(size))
                .map(|n| EditRecordChange {
                    key: wide(1, n),
                    expected: EditRecordExpected::Missing,
                    value: Some(n.to_le_bytes().to_vec()),
                })
                .collect();
            assert_eq!(records.apply(changes).unwrap(), EditRecordApply::Applied);
        }
        // Deletes and replacements, guarded by the stored values.
        for start in (0..size).step_by(300) {
            let changes = (start..(start + 300).min(size))
                .filter(|n| n % 3 != 1)
                .map(|n| EditRecordChange {
                    key: wide(1, n),
                    expected: EditRecordExpected::ExactBytes(n.to_le_bytes().to_vec()),
                    value: (n % 3 == 2).then(|| vec![1; 8]),
                })
                .collect();
            assert_eq!(records.apply(changes).unwrap(), EditRecordApply::Applied);
        }
        // The window over the whole kind (the buffer written first), then point
        // reads, of the file.
        let (mut after, mut walked) = (None, 0);
        loop {
            let page = records.keys_after(1, after).unwrap();
            let Some(last) = page.last() else { break };
            walked += page.len();
            after = Some(*last);
        }
        assert_eq!(walked, (0..size).filter(|n| n % 3 != 0).count());
        let probes: Vec<_> = (0..size).step_by(97).map(|n| wide(1, n)).collect();
        let values: Vec<_> = probes
            .chunks(64)
            .flat_map(|keys| records.get_many(keys).unwrap())
            .collect();
        for (key, value) in probes.iter().zip(&values) {
            let n = u32::from_be_bytes(key.key[..4].try_into().unwrap());
            let wanted = match n % 3 {
                0 => None,
                1 => Some(n.to_le_bytes().to_vec()),
                _ => Some(vec![1; 8]),
            };
            assert_eq!(value, &wanted, "record {n}");
        }
        assert!(records.get(wide(1, 1)).unwrap().is_some());
        assert!(records.get(wide(1, size + 1)).unwrap().is_none());
        let work = records.end();
        assert!(
            work.spills == 1 && work.flushes > 1 && work.reads > 0,
            "the merge ran on its file: {work:?}"
        );
        assert_eq!(
            (
                work.spill_scan_steps,
                work.spill_sorts,
                work.spill_auto_indexes
            ),
            (0, 0, 0),
            "{size} records: {work:?}"
        );
    }
    assert!(names(t.path()).is_empty());
}

/// Two spilled merges on two threads in one directory: each answers as its
/// own resident model, and neither sees the other's records.
#[test]
fn concurrent_spilled_merges_are_isolated() {
    let t = Temp::new("merge-records-threads");
    let scratch = MergeScratch::local(t.path().to_path_buf());
    let run = |offset: u32| {
        let scratch = scratch.clone();
        move || {
            let mut model = scratch.begin(RESIDENT_BYTES);
            let mut backed = scratch.begin(RESIDENT_BYTES);
            spill_to_file(&mut backed, 9);
            for n in offset..offset + 1_500 {
                assert_eq!(step(&mut model, n), step(&mut backed, n), "step {n}");
            }
            let records = all(&mut backed);
            assert_eq!(all(&mut model), records);
            (records, backed.end())
        }
    };
    let (one, two) = std::thread::scope(|scope| {
        let one = scope.spawn(run(0));
        let two = scope.spawn(run(100_000));
        (one.join().unwrap(), two.join().unwrap())
    });
    assert!(one.1.spills == 1 && two.1.spills == 1);
    assert_ne!(one.0, two.0, "the two merges hold different records");
    assert!(names(t.path()).is_empty());
}

/// Applies records past the resident bound until a call is refused: the
/// first failure, which ends every later call of the merge.
fn spill_refused(scratch: &MergeScratch) -> Option<PersistenceError> {
    let mut records = scratch.begin(RESIDENT_BYTES);
    records.apply(vec![put(1, b"held")]).unwrap();
    let big = vec![7; BUFFER_BYTES / 4];
    let mut outcome = Ok(EditRecordApply::Applied);
    for n in 0..(RESIDENT_BYTES / big.len() + 1) as u8 {
        outcome = records.apply(vec![EditRecordChange {
            key: key(2, n),
            expected: EditRecordExpected::Missing,
            value: Some(big.clone()),
        }]);
        if outcome.is_err() {
            break;
        }
    }
    assert!(outcome.is_err(), "the spill is refused");
    assert!(records.get(key(1, 1)).is_err(), "the first failure ends it");
    let failure = records.failure().cloned();
    assert_eq!(records.end().spills, 0);
    failure
}

/// A spill directory that is missing, or that this user cannot write,
/// refuses the merge at its first spill, naming the directory; the next
/// merge in a good directory runs.
#[test]
fn an_unusable_spill_directory_refuses_the_merge() {
    use std::os::unix::fs::PermissionsExt;
    let t = Temp::new("merge-records-refused");
    let missing = t.join("missing");
    let Some(PersistenceError::Refused { status }) =
        spill_refused(&MergeScratch::local(missing.clone()))
    else {
        panic!("a missing directory refuses");
    };
    assert!(
        status.starts_with("Unsupported: ") && status.contains(&missing.display().to_string()),
        "{status}"
    );
    let Some(PersistenceError::Refused { status }) = spill_refused(&MergeScratch::default()) else {
        panic!("no directory refuses");
    };
    assert!(
        status.contains("without a merge spill directory"),
        "{status}"
    );
    // A read-only directory: refused at the create, unless this user is
    // one the mode does not stop (root).
    let locked = t.join("locked");
    std::fs::create_dir(&locked).unwrap();
    let scratch = MergeScratch::local(locked.clone());
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::write(locked.join("probe"), b"").is_ok() {
        eprintln!("NOT_RUN: a read-only directory does not stop this user");
    } else {
        let Some(PersistenceError::Refused { status }) = spill_refused(&scratch) else {
            panic!("a read-only directory refuses");
        };
        assert!(
            status.starts_with("Unavailable: the merge spill in "),
            "{status}"
        );
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut good = MergeScratch::local(t.path().to_path_buf()).begin(RESIDENT_BYTES);
    spill_to_file(&mut good, 1);
    assert!(good.failure().is_none());
    assert_eq!(good.end().spills, 1);
}

/// A tmpfs directory is never used for a spill: the merge is refused.
#[test]
fn a_tmpfs_spill_directory_is_refused() {
    // Chosen by filesystem type, not by its name in words: a folder this
    // kernel holds (in RAM) that is not a local disk.
    let tmpfs = ["/dev/shm", "/run/user", "/tmp"].into_iter().find(|path| {
        let path = Path::new(path);
        layerfs_persistence::one_kernel(path)
            && layerfs_persistence::local_filesystem(path).is_err()
    });
    if cfg!(target_os = "linux") && Path::new("/dev/shm").is_dir() {
        assert_eq!(tmpfs, Some("/dev/shm"), "/dev/shm is a tmpfs on Linux");
    }
    let Some(tmpfs) = tmpfs else {
        eprintln!("NOT_RUN: no tmpfs folder here");
        return;
    };
    let directory = Path::new(tmpfs).join(format!("layerfs-merge-tmpfs-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let scratch = MergeScratch::local(directory.clone());
    assert_eq!(scratch.directory(), None);
    let Some(PersistenceError::Refused { status }) = spill_refused(&scratch) else {
        panic!("a tmpfs directory refuses");
    };
    assert!(
        status.starts_with("Unsupported: ") && status.contains("on filesystem tmpfs (0x1021994)"),
        "{status}"
    );
    assert!(names(&directory).is_empty());
    std::fs::remove_dir_all(&directory).unwrap();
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
