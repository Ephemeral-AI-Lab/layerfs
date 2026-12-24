//! #1439: two ordinary Workspace Commits on two Branches of one Store, from
//! two Store services (two daemons), that store the same new file at the same
//! time (a second test: from one service). One Branch edited the file `cap`
//! times before, a Commit each, so its Commit stores the file at the chain
//! depth cap. The other Branch adds the same bytes as a new file, many other
//! files, and a similar file. Every Commit succeeds, and then every file must
//! read back.
//!
//! These two are smoke tests. They ask that files were lost to the other
//! Commit, which does not show that a delta was chosen on one in flight: a run
//! can pass without the fix. The orders that prove it are fixed in
//! `layerfs-persistence/tests/postgresql/unsettled_bases.rs`.
//!
//! Nothing is held or injected: the Commits race, each round from another
//! offset, until one round had the race the test is about; without it in 48
//! rounds (`LAYERFS_BASE_RACE_ROUNDS`) the test fails. Needs
//! `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::adversary::{commit, verdict, Service, TestStore, Verdict};
use crate::chains::{decode, noise, whole};
use layerfs_persistence::Handles;
use layerfs_storage::{Storage, StoragePolicy};
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::store::BoundWorkspace;
use std::sync::Barrier;
use std::time::Duration;

/// Files raced in one round, each with a history of its own.
const FILES: usize = 8;
/// Unlike files of 120 KiB in the large Commit: three waves of 16 MiB.
const UNLIKE: usize = 400;
const BYTES: usize = 8 * 1024;

fn knob(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// Version `at` of file `file` in `round`: 512 bytes rewritten a version, so
/// version 16 shares nothing with version 0, as a file that keeps changing.
fn version(round: u64, file: usize, at: usize) -> Vec<u8> {
    let seed = 1 + round * 1_000_000 + file as u64 * 1_000;
    let mut bytes = noise(seed, BYTES);
    for edit in 1..=at {
        let start = (edit - 1) * 512 % BYTES;
        bytes[start..start + 512].copy_from_slice(&noise(seed + edit as u64, 512));
    }
    bytes
}

fn put(workspace: &BoundWorkspace, files: &[(String, Vec<u8>)]) {
    let mut m = Mutation::new(workspace).unwrap();
    for (path, bytes) in files {
        m.write(path, bytes, Some(0o644)).unwrap();
    }
    m.finish().unwrap();
}

/// Commits; answers how many whole-file records the Commit made, whether or
/// not another writer stored the file first.
fn committed(workspace: &BoundWorkspace, what: &str) -> usize {
    let answer = commit(workspace);
    match (verdict(&answer), answer) {
        (Verdict::Committed(_), Ok(success)) => {
            let depths = success.saved.delta.whole_file_depths;
            depths.iter().sum::<u64>() as usize
        }
        (other, _) => panic!("{what}: {other:?}"),
    }
}

/// The stored chain depth of the whole-file object of `bytes`.
fn depth(store: &TestStore, bytes: &[u8]) -> Option<usize> {
    let row = store
        .admin()
        .query_opt(
            "SELECT pack_id, ancestors FROM object_location WHERE object_id=$1",
            &[&whole(bytes).id().as_bytes().as_slice()],
        )
        .unwrap()?;
    let list: Option<Vec<u8>> = row.get(1);
    Some(decode(row.get(0), &list.unwrap_or_default()).len())
}

/// What a storage reader of a session of its own answers for the object of
/// `bytes`: the cause the Workspace's read names only by its class.
fn object(store: &TestStore, bytes: &[u8]) -> String {
    let handles = store.handles();
    let Handles::Postgres(postgres) = &handles else {
        unreachable!()
    };
    let storage = Storage::new(postgres.storage.clone()).unwrap();
    let read = storage.reader().unwrap().read_objects(&[whole(bytes).id()]);
    let answer = read.map(|read| read.len());
    drop(storage);
    handles.close();
    format!("{answer:?}")
}

fn read(workspace: &BoundWorkspace, path: &str, length: usize) -> Result<Vec<u8>, String> {
    let m = Mutation::new(workspace).map_err(|error| format!("{error:?}"))?;
    let stat = m.resolve(path).map_err(|error| format!("{error:?}"))?;
    let mut bytes = Vec::new();
    while bytes.len() < length {
        let piece = m
            .read(stat.serial, bytes.len() as u64, 128 << 10)
            .map_err(|error| format!("{error:?}"))?;
        if piece.is_empty() {
            break;
        }
        bytes.extend_from_slice(&piece);
    }
    m.finish().map_err(|error| format!("{error:?}"))?;
    Ok(bytes)
}

#[test]
fn two_commits_that_store_one_new_file_at_once_read_back() {
    rounds("base-race", false, false);
}

/// The same, from two Workspaces of one Store service (one daemon).
#[test]
fn two_commits_of_one_service_that_store_one_new_file_at_once_read_back() {
    rounds("base-race-one", true, false);
}

/// The same with selection's checks off and each choice older than the
/// landing before its check: the large Commit is refused because the reader
/// does not read its record back. Made again, it succeeds and reads back.
#[test]
fn a_commit_whose_record_does_not_read_back_succeeds_when_made_again() {
    rounds("base-race-refused", false, true);
}

fn rounds(label: &str, one_service: bool, last_check_alone: bool) {
    let Some(store) = TestStore::postgres(label, &[("/seed", b"seed\n")]) else {
        return;
    };
    let cap = usize::from(StoragePolicy::frozen_default().whole_file_delta_max_depth());
    let rounds = knob("LAYERFS_BASE_RACE_ROUNDS", 48);
    let edits = store.open();
    let second = (!one_service).then(|| store.open());
    let imports = second.as_ref().unwrap_or(&edits);
    let (mut failures, mut reached) = (Vec::new(), false);
    for round in 0..rounds {
        let raced = race(&store, &edits, imports, round, cap, last_check_alone);
        failures.extend(raced.unreadable);
        reached |= match last_check_alone {
            false => raced.lost > 0,
            true => raced
                .refused
                .is_some_and(|why| why.contains("Unreadable { cause: ")),
        };
        // A few rounds in any case: each is another interleaving.
        if reached && round >= 3 {
            break;
        }
    }
    if let Some(second) = second {
        second.stop();
    }
    edits.stop();
    assert!(reached, "no round of {rounds} had the race");
    assert!(
        failures.is_empty(),
        "every Commit succeeded, but {} files do not read back: {failures:#?}",
        failures.len()
    );
}

struct Raced {
    /// Files the edit won that the large Commit had made too.
    lost: usize,
    /// Why the large Commit was refused before it was made again.
    refused: Option<String>,
    unreadable: Vec<String>,
}

fn race(
    store: &TestStore,
    edits: &Service,
    imports: &Service,
    round: u64,
    cap: usize,
    last_check_alone: bool,
) -> Raced {
    let offset = Duration::from_millis(round % 12 * 25);
    let edited = edits.bind(store.fork(&format!("edits{round}")));
    let branch = store.fork(&format!("imports{round}"));
    let imported = imports.bind(branch);
    // The first Branch: `cap` Commits, each editing every file.
    for at in 0..cap {
        let files: Vec<_> = (0..FILES)
            .map(|file| (format!("/f{file}"), version(round, file, at)))
            .collect();
        put(&edited, &files);
        committed(&edited, "an earlier edit");
    }
    // The second Branch: the first one's next versions as new files, unlike
    // files, and among those one file similar to each new one.
    let same: Vec<_> = (0..FILES)
        .map(|file| (format!("/a{file}"), version(round, file, cap)))
        .collect();
    let similar: Vec<_> = (0..FILES)
        .map(|file| {
            let mut bytes = version(round, file, cap);
            bytes[4000..4016].copy_from_slice(b"a similar file..");
            (format!("/m{:03}-similar", 150 + file * 30), bytes)
        })
        .collect();
    let mut all = same.clone();
    let mut unlike = (0..UNLIKE).map(|n| {
        let seed = 77 + round * 1_000_000 + n as u64;
        (
            format!("/m{n:03}"),
            noise(seed.wrapping_mul(0x5851_f42d), 120 * 1024),
        )
    });
    for (file, similar) in similar.iter().enumerate() {
        all.extend(unlike.by_ref().take(if file == 0 { 150 } else { 30 }));
        all.push(similar.clone());
    }
    all.extend(unlike);
    put(&imported, &all);
    if last_check_alone {
        let handle = imports.service.store.producer().unwrap();
        let handle = handle.keeping_ordinals().retaining_inode_locators();
        handle.set_save_settles(false);
        handle.set_lands_late(1);
        imports.service.store.set_producer(handle);
    }
    let start = Barrier::new(2);
    let (refused, made) = std::thread::scope(|scope| {
        let large = scope.spawn(|| {
            start.wait();
            if !last_check_alone {
                return (None, committed(&imported, "the large Commit"));
            }
            let refused = match verdict(&commit(&imported)) {
                Verdict::Committed(_) => return (None, 0),
                Verdict::Refused(why) => why,
                other => panic!("the large Commit: {other:?}"),
            };
            println!("REFUSED {refused}");
            // The Workspace kept its changes; its next handle is an ordinary one.
            let made = committed(&imported, "the large Commit made again");
            (Some(refused), made)
        });
        scope.spawn(|| {
            start.wait();
            std::thread::sleep(offset);
            for (file, (_, bytes)) in same.iter().enumerate() {
                put(&edited, &[(format!("/f{file}"), bytes.clone())]);
                committed(&edited, "the last edit");
            }
        });
        large.join().unwrap()
    });
    edits.unmount(edited);
    imports.unmount(imported);
    let depths = |files: &[(String, Vec<u8>)]| -> Vec<Option<usize>> {
        files.iter().map(|(_, bytes)| depth(store, bytes)).collect()
    };
    // The large Commit made `made` whole-file records. Of its files, those
    // another Commit won are the edit's, at the cap; it made a record of
    // each of the others, so what it made beyond them is what it lost.
    let edits_won = same
        .iter()
        .filter(|(_, bytes)| depth(store, bytes) == Some(cap));
    let lost = (made + edits_won.count()).saturating_sub(all.len());
    println!(
        "BASE_RACE {{\"round\":{round},\"offset_ms\":{},\"lost\":{lost},\"same_depths\":\"{:?}\",\"similar_depths\":\"{:?}\"}}",
        offset.as_millis(),
        depths(&same),
        depths(&similar)
    );
    let fresh = store.open();
    let reader = fresh.bind(branch);
    let mut failures = Vec::new();
    for (path, bytes) in same.iter().chain(&similar) {
        match read(&reader, path, bytes.len()) {
            Ok(read) => assert!(&read == bytes, "round {round} {path}: other bytes"),
            Err(error) => failures.push(format!(
                "round {round} {path}: {error}; its object: {}",
                object(store, bytes)
            )),
        }
    }
    let _ = fresh.try_unmount(reader);
    fresh.abandon();
    Raced {
        lost,
        refused,
        unreadable: failures,
    }
}

/// The statement that inserts the rows refuses a delta past the depth cap
/// the Store has, here lowered under a running service, and with it the whole
/// Commit: small, so its rows go with the history in one transaction, or of
/// several waves. The Workspace keeps its changes, nothing is published, and
/// the same Commit made again, the cap restored, succeeds and reads back.
#[test]
fn a_commit_the_statement_refuses_succeeds_when_made_again() {
    let Some(store) = TestStore::postgres("statement-refuses", &[("/seed", b"seed\n")]) else {
        return;
    };
    let service = store.open();
    let branch = store.fork("again");
    let workspace = service.bind(branch);
    let cap = |cap: i64| {
        let sql = "UPDATE store_policy SET whole_file_delta_max_depth=$1";
        assert_eq!(store.admin().execute(sql, &[&cap]).unwrap(), 1);
    };
    let stored = i64::from(StoragePolicy::frozen_default().whole_file_delta_max_depth());
    let mut files = vec![("/a".to_owned(), version(0, 0, 0))];
    put(&workspace, &files);
    committed(&workspace, "the first version");
    for (at, unlike) in [(1, 0), (2, 300)] {
        files[0].1 = version(0, 0, at);
        files.extend((0..unlike).map(|n| (format!("/m{n:03}"), noise(n + 9_000, 120 * 1024))));
        put(&workspace, &files);
        let commits = store.commit_rows();
        cap(0);
        let Verdict::Refused(why) = verdict(&commit(&workspace)) else {
            panic!("the Commit was not refused");
        };
        cap(stored);
        println!("REFUSED {why}");
        assert!(why.contains("delta chain past its depth cap"), "{why}");
        assert_eq!(store.commit_rows(), commits, "nothing was published");
        for (path, bytes) in &files {
            assert!(
                read(&workspace, path, bytes.len()).as_ref() == Ok(bytes),
                "{path}"
            );
        }
        committed(&workspace, "the same Commit again");
        assert_eq!(depth(&store, &files[0].1), Some(at));
        let fresh = store.open();
        let reader = fresh.bind(branch);
        for (path, bytes) in &files {
            assert!(
                read(&reader, path, bytes.len()).as_ref() == Ok(bytes),
                "{path}"
            );
        }
        fresh.unmount(reader);
        fresh.stop();
    }
    service.unmount(workspace);
    service.stop();
}
