//! #355: merges past the former merge caps. A3: moving a directory with more
//! descendants than the former in-memory build budget (65,536 topology
//! entries) builds a new directory holding all of them in the merged root.
//! A move of `n` files makes about `2n` candidate paths; past the former path
//! cap (262,144) the merge keeps its paths in sorted runs in the merge's
//! records (#355 (d)).
//!
//! The larger moves reuse a prepared Store (AGENTS section 2): run
//! `prepare_a3_fixtures` once with `LAYERFS_355_FIXTURES` set to a directory;
//! it writes each missing `a3-<files>.sqlite`, closed, with the move and the small change
//! on two Branches. Each merge test copies one and merges the copy, so only
//! the merge runs in its process.
use crate::installed;
use crate::support;
use crate::view;

use layerfs_protocol::sdk::SdkValue;
use std::fs;
use std::time::Instant;
use support::{write, Fixture};

/// The former in-memory build budget.
const BUDGET: usize = 65_536;

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn mv(from: &str, to: &str) -> SdkValue {
    SdkValue::map([("op", text("mv")), ("from", text(from)), ("to", text(to))])
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        text.push_str(&format!("{byte:02x}"));
        text
    })
}

/// The root of a Commit or layer node (hex), from the Store file.
fn root_of(fixture: &Fixture, node: &str) -> String {
    let sql = rusqlite::Connection::open(&fixture.host.config.path).unwrap();
    let root: Vec<u8> = sql
        .query_row(
            "SELECT root_id FROM \"commit\" WHERE commit_id=?1
             UNION ALL SELECT root_id FROM layer WHERE layer_id=?1",
            [unhex(node)],
            |row| row.get(0),
        )
        .unwrap();
    hex(&root)
}

/// Serials each side changed from the merge base: what the merge by serial
/// decides walks (#355 M1), counted after the merge.
fn changed_serials(fixture: &Fixture, merged: &SdkValue) -> (u64, u64) {
    let viewer = view::Viewer::open(
        &fixture.host.config.path,
        installed::BINDING,
        installed::CURSOR,
    );
    let base = root_of(fixture, merged.get_text("mergeBase").unwrap());
    let Some(SdkValue::List(sources)) = merged.get("sources") else {
        panic!("merge sources: {merged:?}");
    };
    let side = |index: usize| root_of(fixture, sources[index].get_text("node").unwrap());
    (
        viewer.changed(&base, &side(0)),
        viewer.changed(&base, &side(1)),
    )
}

fn stat(fixture: &Fixture, path: &str) -> Option<String> {
    fixture
        .try_call(
            "file.stat",
            vec![("branch", text("merged")), ("path", text(path))],
        )
        .ok()
        .and_then(|value| value.get_text("type").map(str::to_owned))
}

/// Spill files of a merge left with a name in the merge spill folder: none,
/// as each is unlinked as soon as it is opened.
fn spill_names(fixture: &Fixture) -> usize {
    let folder = fixture.service.store.merge_spill_directory().unwrap();
    std::fs::read_dir(folder)
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with(".layerfs-merge-")
        })
        .count()
}

/// Merge owners and records in the Store file's former merge tables, which
/// no merge writes any more: a merge's records stay in its process.
fn scratch(fixture: &Fixture) -> (i64, i64) {
    let sql = rusqlite::Connection::open(&fixture.host.config.path).unwrap();
    let count = |table: &str| {
        sql.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    (count("merge_operation"), count("merge_record"))
}

/// A Store holding `count` empty files in `/big`, with `left` moving `/big`
/// to `/moved` and `right` changing `/small.txt`.
fn prepare(label: &str, count: usize) -> Fixture {
    let fixture = Fixture::new(label, |source| {
        let big = source.join("big");
        fs::create_dir(&big).unwrap();
        for n in 0..count {
            fs::write(big.join(format!("f{n:07}")), b"").unwrap();
        }
        fs::write(source.join("small.txt"), b"small\n").unwrap();
        count + 2
    });
    fixture.fork("left");
    fixture.fork("right");
    fixture.apply("left", vec![mv("/big", "/moved")]);
    fixture.apply("right", vec![write("/small.txt", "small, changed\n")]);
    fixture
}

fn fixtures() -> std::path::PathBuf {
    std::env::var_os("LAYERFS_355_FIXTURES")
        .expect("LAYERFS_355_FIXTURES names the prepared fixtures")
        .into()
}

/// An independent copy of the prepared Store for `count` files.
fn prepared(label: &str, count: usize) -> Fixture {
    let store = fixtures().join(format!("a3-{count}.sqlite"));
    assert!(store.exists(), "run prepare_a3_fixtures first: {store:?}");
    Fixture::open(installed::Fixture::cloned(label, &store, count + 2))
}

/// Merges `left` with `right` and checks the merged tree.
fn merge_moved(fixture: Fixture, count: usize) {
    let merged = merge(&fixture, "left", &format!("moved={count}"));
    assert_eq!(stat(&fixture, "/big"), None);
    assert_eq!(stat(&fixture, "/moved").as_deref(), Some("dir"));
    for n in [0, count / 2, count - 1] {
        let path = format!("/moved/f{n:07}");
        assert_eq!(stat(&fixture, &path).as_deref(), Some("file"), "{path}");
    }
    drop(merged);
    small_changed(&fixture);
    fixture.cleanup();
}

fn small_changed(fixture: &Fixture) {
    let small = fixture.call(
        "file.read",
        vec![("branch", text("merged")), ("path", text("/small.txt"))],
    );
    assert_eq!(small.get_text("text"), Some("small, changed\n"));
}

/// Merges `left` with `right` into `merged`, printing one `SDK_MERGE_A3`
/// line labelled `case`; the merge must succeed and leave no records.
fn merge(fixture: &Fixture, left: &str, case: &str) -> SdkValue {
    let before = fixture.work();
    let writer = || {
        let writer = fixture.service.opened.diagnostics().unwrap().writer;
        (writer.write_transactions, writer.transaction_ns)
    };
    let writer_before = writer();
    let records = fixture.service.store.merge_record_work();
    let recording = layerfs_store_service::telemetry::Recording::start();
    let merge_start = Instant::now();
    let merged = fixture.try_call(
        "branch.merge",
        vec![
            ("branch", text(left)),
            ("with", text("right")),
            ("name", text("merged")),
        ],
    );
    let merge_ms = merge_start.elapsed().as_millis();
    let writer_after = writer();
    // The publish's own write: its writer hold, and the merge's whole lane.
    let publish_us = recording
        .finish()
        .iter()
        .filter_map(|report| report.root())
        .find(|root| root.name() == "branch.merge.publish")
        .map(|root| root.elapsed().as_micros());
    let mut records_after = fixture.service.store.merge_record_work();
    records_after.reads -= records.reads;
    records_after.flushes -= records.flushes;
    records_after.spills -= records.spills;
    records_after.spill_ns -= records.spill_ns;
    // Writer transactions: the history writes, the merge's publish among
    // them; a merge's records cost the Store none.
    let history_writes = writer_after.0 - writer_before.0;
    let history_ns = writer_after.1 - writer_before.1;
    let changed = merged
        .as_ref()
        .map(|merged| changed_serials(fixture, merged))
        .ok();
    println!(
        "SDK_MERGE_A3 {case} changed_serials={changed:?} merge_ms={merge_ms} publish_us={publish_us:?} history_writes={history_writes} history_write_ns={history_ns} records={records_after:?} work={:?} kind={:?} root={:?}",
        fixture.since(before),
        merged.as_ref().map(|value| value.get_text("kind")),
        merged.as_ref().map(|value| value.get_text("root")),
    );
    assert_eq!(scratch(fixture), (0, 0), "no record reached the Store");
    assert_eq!(spill_names(fixture), 0, "the merge left no spill file");
    let merged = merged.expect("the merge succeeds");
    assert_eq!(merged.get_text("kind"), Some("Merged"));
    merged
}

/// File counts of the prepared moves: about 70,000, 200,000 and 270,000
/// candidate paths, the last past the former 262,144-path cap.
const PREPARED: [usize; 3] = [35_000, 100_000, 135_000];

#[test]
#[ignore = "setup: writes the prepared Stores into LAYERFS_355_FIXTURES"]
fn prepare_a3_fixtures() {
    let directory = fixtures();
    fs::create_dir_all(&directory).unwrap();
    for count in PREPARED {
        // A prepared Store is kept: merges of it compare across builds.
        let store = directory.join(format!("a3-{count}.sqlite"));
        if store.exists() {
            continue;
        }
        let start = Instant::now();
        let host = prepare(&format!("sdk-merge-a3-prepare-{count}"), count).close();
        fs::copy(&host.config.path, &store).unwrap();
        println!(
            "SDK_MERGE_A3_PREPARED files={count} store={store:?} bytes={} ms={}",
            fs::metadata(&store).unwrap().len(),
            start.elapsed().as_millis()
        );
        host.cleanup();
    }
}

#[test]
#[ignore = "needs the prepared Stores in LAYERFS_355_FIXTURES"]
fn a3_move_of_70k_candidate_paths() {
    merge_moved(prepared("sdk-merge-a3-35k", PREPARED[0]), PREPARED[0]);
}

#[test]
#[ignore = "needs the prepared Stores in LAYERFS_355_FIXTURES"]
fn a3_move_of_100k_files() {
    merge_moved(prepared("sdk-merge-a3-100k", PREPARED[1]), PREPARED[1]);
}

#[test]
#[ignore = "needs the prepared Stores in LAYERFS_355_FIXTURES"]
fn a3_move_past_the_former_path_cap() {
    merge_moved(prepared("sdk-merge-a3-135k", PREPARED[2]), PREPARED[2]);
}

#[test]
fn a3_directory_move_past_the_former_budget() {
    let count = BUDGET + 34_464;
    merge_moved(prepare("sdk-merge-a3", count), count);
}

/// Directories and files per directory of the deep move (#355 M1).
const DEEP: (usize, usize) = (1_000, 100);
/// Files of the both-sides case, and how many of them both sides edit.
const BOTH: (usize, usize) = (100_000, 1_000);

fn five_lines(n: usize) -> String {
    format!("{n}\n2\n3\n4\n5\n")
}

/// A Store whose `/deep` holds [`DEEP`] directories of empty files, with
/// `left` moving `/deep` to `/moved` and `right` changing `/small.txt`.
fn prepare_deep(label: &str) -> Fixture {
    let (directories, files) = DEEP;
    let fixture = Fixture::new(label, |source| {
        for d in 0..directories {
            let directory = source.join(format!("deep/d{d:04}"));
            fs::create_dir_all(&directory).unwrap();
            for n in 0..files {
                fs::write(directory.join(format!("f{n:03}")), b"").unwrap();
            }
        }
        fs::write(source.join("small.txt"), b"small\n").unwrap();
        1 + directories * (files + 1) + 1
    });
    fixture.fork("left");
    fixture.fork("right");
    fixture.apply("left", vec![mv("/deep", "/moved")]);
    fixture.apply("right", vec![write("/small.txt", "small, changed\n")]);
    fixture
}

/// A Store whose `/big` holds [`BOTH`] five-line files, with `left` moving
/// `/big` to `/moved` and editing line 1 of the first files, and `right`
/// editing line 5 of the same files and `/small.txt`.
fn prepare_both(label: &str) -> Fixture {
    let (count, edited) = BOTH;
    let fixture = Fixture::new(label, |source| {
        let big = source.join("big");
        fs::create_dir(&big).unwrap();
        for n in 0..count {
            fs::write(big.join(format!("f{n:07}")), five_lines(n)).unwrap();
        }
        fs::write(source.join("small.txt"), b"small\n").unwrap();
        count + 2
    });
    fixture.fork("left");
    fixture.fork("right");
    let mut left = vec![mv("/big", "/moved")];
    left.extend((0..edited).map(|n| write(&format!("/moved/f{n:07}"), "left\n2\n3\n4\n5\n")));
    fixture.apply("left", left);
    let mut right = vec![write("/small.txt", "small, changed\n")];
    right.extend(
        (0..edited).map(|n| write(&format!("/big/f{n:07}"), format!("{n}\n2\n3\n4\nright\n"))),
    );
    fixture.apply("right", right);
    fixture
}

/// Writes the prepared Store `name` into `LAYERFS_355_FIXTURES` unless it
/// is there.
fn prepare_named(name: &str, prepare: fn(&str) -> Fixture) {
    let directory = fixtures();
    fs::create_dir_all(&directory).unwrap();
    let store = directory.join(format!("{name}.sqlite"));
    if store.exists() {
        return;
    }
    let start = Instant::now();
    let host = prepare(&format!("sdk-merge-m1-prepare-{name}")).close();
    fs::copy(&host.config.path, &store).unwrap();
    println!(
        "SDK_MERGE_M1_PREPARED {name} store={store:?} bytes={} ms={}",
        fs::metadata(&store).unwrap().len(),
        start.elapsed().as_millis()
    );
    host.cleanup();
}

#[test]
#[ignore = "setup: writes the prepared Store into LAYERFS_355_FIXTURES"]
fn prepare_m1_deep_fixture() {
    prepare_named("deep-1000x100", prepare_deep);
}

#[test]
#[ignore = "setup: writes the prepared Store into LAYERFS_355_FIXTURES"]
fn prepare_m1_both_fixture() {
    prepare_named("both-100000", prepare_both);
}

fn prepared_named(label: &str, name: &str, entries: usize) -> Fixture {
    let store = fixtures().join(format!("{name}.sqlite"));
    assert!(store.exists(), "run prepare_m1_fixtures first: {store:?}");
    Fixture::open(installed::Fixture::cloned(label, &store, entries))
}

#[test]
#[ignore = "needs the prepared Stores in LAYERFS_355_FIXTURES"]
fn m1_move_of_a_deep_tree() {
    let (directories, files) = DEEP;
    let fixture = prepared_named(
        "sdk-merge-m1-deep",
        "deep-1000x100",
        1 + directories * (files + 1) + 1,
    );
    merge(&fixture, "left", "deep=1000x100");
    assert_eq!(stat(&fixture, "/deep"), None);
    for path in ["/moved/d0000/f000", "/moved/d0999/f099"] {
        assert_eq!(stat(&fixture, path).as_deref(), Some("file"), "{path}");
    }
    small_changed(&fixture);
    fixture.cleanup();
}

/// The 100k move again, into a directory below the root.
#[test]
#[ignore = "needs the prepared Stores in LAYERFS_355_FIXTURES"]
fn m1_move_of_100k_files_into_a_directory() {
    let count = PREPARED[1];
    let fixture = prepared("sdk-merge-m1-nested", count);
    fixture.fork("nested");
    fixture.apply(
        "nested",
        vec![
            support::operation("mkdir", "/nest"),
            mv("/big", "/nest/moved"),
        ],
    );
    merge(&fixture, "nested", &format!("nested={count}"));
    assert_eq!(stat(&fixture, "/big"), None);
    for n in [0, count - 1] {
        let path = format!("/nest/moved/f{n:07}");
        assert_eq!(stat(&fixture, &path).as_deref(), Some("file"), "{path}");
    }
    small_changed(&fixture);
    fixture.cleanup();
}

#[test]
#[ignore = "needs the prepared Stores in LAYERFS_355_FIXTURES"]
fn m1_both_sides_change_1000_moved_files() {
    let (count, edited) = BOTH;
    let fixture = prepared_named("sdk-merge-m1-both", "both-100000", count + 2);
    merge(&fixture, "left", &format!("both={count}/{edited}"));
    assert_eq!(stat(&fixture, "/big"), None);
    for n in [0, edited - 1] {
        let read = fixture.call(
            "file.read",
            vec![
                ("branch", text("merged")),
                ("path", text(&format!("/moved/f{n:07}"))),
            ],
        );
        assert_eq!(read.get_text("text"), Some("left\n2\n3\n4\nright\n"));
    }
    let untouched = fixture.call(
        "file.read",
        vec![
            ("branch", text("merged")),
            ("path", text(&format!("/moved/f{:07}", count - 1))),
        ],
    );
    assert_eq!(
        untouched.get_text("text"),
        Some(five_lines(count - 1).as_str())
    );
    small_changed(&fixture);
    fixture.cleanup();
}

/// A refused merge leaves no records either.
#[test]
fn a_conflicted_merge_leaves_no_records() {
    let fixture = Fixture::new("sdk-merge-records", |source| {
        fs::write(source.join("small.txt"), b"small\n").unwrap();
        1
    });
    fixture.fork("left");
    fixture.fork("right");
    fixture.apply("left", vec![write("/small.txt", "left\n")]);
    fixture.apply("right", vec![write("/small.txt", "right\n")]);
    let refused = fixture
        .try_call(
            "branch.merge",
            vec![
                ("branch", text("left")),
                ("with", text("right")),
                ("name", text("merged")),
            ],
        )
        .expect_err("both sides changed the file");
    assert_eq!(refused.code, "Conflict");
    assert!(fixture.service.store.merge_record_work().batches > 0);
    assert_eq!(scratch(&fixture), (0, 0));
    assert_eq!(spill_names(&fixture), 0);
    fixture.cleanup();
}

/// A merge's records past the resident bound spill to the local folder and
/// cost the SQLite Store's writer no transaction and no statement, at two
/// sizes 10x apart (about 10 MB and 100 MB of records).
#[test]
fn records_past_the_resident_bound_cost_the_store_nothing() {
    use layerfs_content::{
        EditRecordApply, EditRecordChange, EditRecordExpected, EditRecordKey, IndexedEditBacking,
    };
    let fixture = Fixture::new("sdk-merge-spill", |source| {
        fs::write(source.join("small.txt"), b"small\n").unwrap();
        1
    });
    let record = |n: u32| {
        let mut key = [0; 32];
        key[..4].copy_from_slice(&n.to_be_bytes());
        EditRecordChange {
            key: EditRecordKey { kind: 7, key },
            expected: EditRecordExpected::Missing,
            value: Some(vec![(n % 251) as u8; 1000]),
        }
    };
    for batches in [160u32, 1_600] {
        let writer = || fixture.service.opened.diagnostics().unwrap().writer;
        let before = writer();
        let (work, failure) = fixture
            .service
            .store
            .merge_records(|records| {
                for batch in 0..batches {
                    let changes = (batch * 60..batch * 60 + 60).map(record).collect();
                    assert_eq!(records.apply(changes).unwrap(), EditRecordApply::Applied);
                }
                assert_eq!(
                    records.get(record(batches * 30).key).unwrap(),
                    record(batches * 30).value
                );
                records.work()
            })
            .unwrap();
        let after = writer();
        assert!(failure.is_none(), "{failure:?}");
        assert!(work.spills == 1 && work.flushes > 0, "{work:?}");
        assert_eq!(
            (after.transactions, after.statements),
            (before.transactions, before.statements),
            "{batches} batches: {work:?}"
        );
        println!("SDK_MERGE_SPILL batches={batches} records={work:?}");
    }
    assert_eq!(scratch(&fixture), (0, 0));
    assert_eq!(spill_names(&fixture), 0);
    fixture.cleanup();
}

/// A merge past the resident bound whose spill folder is not on a local disk
/// is refused `Unsupported`, its message naming the folder and why in words
/// (the filesystem, for one on tmpfs), never Rust Debug text.
#[test]
fn a_spill_refused_for_its_folder_is_unsupported_in_words() {
    use layerfs_content::{
        EditRecordChange, EditRecordExpected, EditRecordKey, IndexedEditBacking,
    };
    let refusal = |folder: &std::path::Path| {
        let mut records = layerfs_persistence::MergeScratch::local(folder.to_path_buf()).begin();
        for batch in 0..200u32 {
            let changes = (batch * 60..batch * 60 + 60)
                .map(|n: u32| {
                    let mut key = [0; 32];
                    key[..4].copy_from_slice(&n.to_be_bytes());
                    EditRecordChange {
                        key: EditRecordKey { kind: 7, key },
                        expected: EditRecordExpected::Missing,
                        value: Some(vec![(n % 251) as u8; 1000]),
                    }
                })
                .collect();
            if records.apply(changes).is_err() {
                break;
            }
        }
        let failure = records.failure().cloned().expect("refused past the bound");
        // A Commit's merge carries it as its storage failure
        // (`CommitError::Storage(failure.into())`), mapped the same way.
        let commit = layerfs_storage::StorageError::from(failure.clone());
        let in_commit = layerfs_store_service::lookup::spill_refusal(&commit);
        let refused = layerfs_store_service::lookup::merge_failure(failure);
        assert_eq!(in_commit.as_ref(), Some(&refused), "{commit}");
        refused
    };
    let disk_full =
        layerfs_storage::StorageError::from(layerfs_storage::port::PersistenceError::Refused {
            status: "Capacity".to_owned(),
        });
    assert!(
        layerfs_store_service::lookup::spill_refusal(&disk_full).is_none(),
        "a Store's own refusal is not a spill's"
    );
    let in_words = |refused: &layerfs_protocol::sdk::SdkRefusal, folder: &std::path::Path| {
        assert_eq!(refused.code, "Unsupported", "{refused:?}");
        let named = format!("the merge spill directory {} ", folder.display());
        assert!(refused.message.starts_with(&named), "{refused:?}");
        for debug in ["{", "}", "Refused", "pack persistence", "Unsupported:"] {
            assert!(!refused.message.contains(debug), "{refused:?}");
        }
    };
    let missing = std::env::temp_dir().join(format!("layerfs-no-spill-{}", std::process::id()));
    let refused = refusal(&missing);
    in_words(&refused, &missing);
    assert!(
        refused.message.contains("cannot be examined"),
        "{refused:?}"
    );
    // A tmpfs: where `/proc/mounts` lists one at `/dev/shm` (Linux; the
    // Store names tmpfs on Linux only), else NOT RUN.
    let shm = std::path::Path::new("/dev/shm");
    let tmpfs = std::fs::read_to_string("/proc/mounts").is_ok_and(|mounts| {
        mounts.lines().any(|line| {
            let mut fields = line.split_whitespace().skip(1);
            fields.next() == Some("/dev/shm") && fields.next() == Some("tmpfs")
        })
    });
    if !tmpfs {
        eprintln!("NOT RUN: /proc/mounts lists no tmpfs at /dev/shm");
        return;
    }
    let refused = refusal(shm);
    in_words(&refused, shm);
    assert!(
        refused
            .message
            .contains("is on filesystem tmpfs (0x1021994), not"),
        "{refused:?}"
    );
}

/// The child of [`a_spill_past_the_file_size_limit_is_refused_and_leaves_nothing`],
/// which starts it under a file size limit just past the resident bound,
/// with `SIGXFSZ` ignored: it spills until a call is refused, then prints
/// the refusal.
#[test]
fn spill_size_limit_child() {
    use layerfs_content::{
        EditRecordChange, EditRecordExpected, EditRecordKey, IndexedEditBacking,
    };
    let Some(folder) = std::env::var_os("LAYERFS_SPILL_LIMIT_CHILD") else {
        return;
    };
    let mut records = layerfs_persistence::MergeScratch::local(folder.into()).begin();
    let key = |n: u32| {
        let mut key = [0; 32];
        key[..4].copy_from_slice(&n.to_be_bytes());
        EditRecordKey { kind: 7, key }
    };
    let refused = (0..1_000u32).any(|batch| {
        let changes = (batch * 60..batch * 60 + 60)
            .map(|n| EditRecordChange {
                key: key(n),
                expected: EditRecordExpected::Missing,
                value: Some(vec![(n % 251) as u8; 1000]),
            })
            .collect();
        records.apply(changes).is_err()
    });
    assert!(refused, "60 MB of records under an 8 MiB file size limit");
    assert!(
        records.get(key(0)).is_err(),
        "the first failure ends the merge"
    );
    let failure = records.failure().cloned().unwrap();
    let layerfs_storage::port::PersistenceError::Refused { status } = &failure else {
        panic!("{failure:?}");
    };
    let refusal = layerfs_store_service::lookup::merge_failure(failure.clone());
    // A Commit's merge carries it as its storage failure, mapped the same way.
    let commit = layerfs_storage::StorageError::from(failure.clone());
    let in_commit = layerfs_store_service::lookup::spill_refusal(&commit);
    assert_eq!(in_commit.as_ref(), Some(&refusal), "{commit}");
    let spills = records.end().spills;
    println!(
        "SPILL_REFUSED\t{spills}\t{status}\t{}\t{}",
        refusal.code, refusal.message
    );
}

/// A spill past this process's file size limit (`RLIMIT_FSIZE`) refuses
/// the merge naming the folder, and its file goes with it: the folder is
/// empty once the process ends. The class is `Failed`, not `Capacity`:
/// SQLite writes the rest of a write the limit cut short at the limit
/// itself, which answers `EFBIG`, and reports that as an I/O error
/// (`SQLITE_IOERR_WRITE`); only `ENOSPC`, a full disk, is `SQLITE_FULL`,
/// the `Capacity` refusal.
#[test]
fn a_spill_past_the_file_size_limit_is_refused_and_leaves_nothing() {
    let folder = std::env::temp_dir().join(format!("layerfs-spill-limit-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    assert!(
        layerfs_persistence::local_filesystem(&folder).is_ok(),
        "the test's temporary directory {} is on a local disk",
        folder.display()
    );
    // The shell sets the limit and ignores SIGXFSZ, which an exec keeps, so
    // a write past the limit fails with EFBIG and the child lives. `ulimit
    // -f` counts 512-byte blocks in a POSIX `sh` (dash; bash as `sh`): the
    // limit is 16 pages and 2 KiB past the bound, not on a page boundary.
    let bytes = layerfs_persistence::RESIDENT_BYTES + 16 * 4096 + 2048;
    let child = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "ulimit -f {} && trap '' XFSZ && exec \"$0\" \"$@\"",
            bytes / 512
        ))
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "scale::spill_size_limit_child", "--nocapture"])
        .env("LAYERFS_SPILL_LIMIT_CHILD", &folder)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&child.stderr)
    );
    let line = stdout
        .lines()
        .find_map(|line| line.strip_prefix("SPILL_REFUSED\t"))
        .unwrap_or_else(|| panic!("the child refused no spill: {stdout}"));
    let fields: Vec<&str> = line.splitn(4, '\t').collect();
    let [spills, status, code, message] = fields[..] else {
        panic!("{line}");
    };
    assert_eq!(spills, "1", "the merge opened its file: {line}");
    let named = format!("the merge spill in {}: ", folder.display());
    assert!(
        status.starts_with(&format!("Failed: {named}disk I/O error")),
        "{status}"
    );
    assert_eq!(code, "Failed", "{line}");
    assert!(message.starts_with(&named), "{message}");
    for debug in ["{", "}", "Refused", "pack persistence", "Failed:"] {
        assert!(!message.contains(debug), "{message}");
    }
    let left: Vec<_> = std::fs::read_dir(&folder).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
    std::fs::remove_dir(&folder).unwrap();
}
