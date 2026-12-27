//! #412: a small file read after the ones before it is fetched with the ones
//! behind it, which their inode numbers name. What that fetch cannot have
//! fails apart from the read it runs with: while the content of a later file
//! is missing, or the page of the inode table that holds the later files,
//! every other file still reads back its own bytes, and only a file that
//! needs what is missing is refused. In a Store made for the test, the
//! location row of one object is removed, as `level_refusals` damages one. On
//! SQLite, and on PostgreSQL (NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`).
use crate::level_refusals::{leaf, remove_location};
use crate::rt;

use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use layerfs_history::{BranchId, BranchSnapshot, HistoryName};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::{
    filesystem::{cache::Cached, root},
    lookup as project,
    store::checked_base,
    SDK_CACHE_BYTES,
};
use rt::{branch_arg, fork_work, path_arg, Opened, Store, BRANCH};

/// Files of the one folder: rows on several inode leaves (100 at most a leaf).
const FILES: usize = 400;
/// The file the second Commit rewrites, so that the inode leaf with its row
/// lies in another pack than the leaf before it: a pack a reader holds answers
/// for its objects without their location rows.
const REWRITTEN: usize = 300;
const NEW: &[u8] = b"rewritten\n";
/// Files read one after the other up to a missing object: enough for the last
/// of them to be fetched with the ones behind it.
const BEFORE: usize = 5;

/// One file of the folder, as Branch `work` holds it.
struct File {
    serial: u64,
    content: ObjectId,
    bytes: Vec<u8>,
    /// The inode leaf with its row.
    leaf: ObjectId,
}

fn bytes(n: usize) -> Vec<u8> {
    format!("the bytes of file {n:04}\n").into_bytes()
}

/// The files in the order of their inode numbers, read before any damage, and
/// Branch `work` itself.
fn files(opened: &Opened) -> (Vec<File>, BranchSnapshot) {
    let service = &opened.service.store;
    let stack = project::project(service, rt::PROJECT).unwrap();
    let (reader, snap) = root::open(service, &stack, BRANCH).unwrap();
    let cached = Cached::new(&reader).unwrap();
    let mut files: Vec<File> = (0..FILES)
        .map(|n| {
            let path = format!("/wide/w{n:04}");
            let entry = cached.entry(snap.root, &path).unwrap().expect(&path);
            File {
                serial: entry.serial,
                content: entry.value.content_root,
                bytes: match n {
                    REWRITTEN => NEW.to_vec(),
                    _ => bytes(n),
                },
                leaf: leaf(&cached, &snap, entry.serial),
            }
        })
        .collect();
    files.sort_by_key(|file| file.serial);
    let work = BranchId::named(rt::stack(), &HistoryName::new(BRANCH).unwrap());
    let snapshot = service
        .published(|history| history.branch_snapshot_with_stack_name(work))
        .unwrap()
        .unwrap()
        .0;
    (files, snapshot)
}

/// One read of a whole file as the kernel sends it to a mount: an operation
/// of its own over the one cache of the Store.
fn read(opened: &Opened, snapshot: &BranchSnapshot, file: &File) -> ContentResult<Vec<u8>> {
    let ports = opened.service.store.ports(snapshot.scope);
    let base = checked_base(ports.client(), snapshot)?;
    let mut out = Vec::new();
    base.plan_read(file.serial, 0, 128 * 1024)?.emit(&mut out)?;
    Ok(out)
}

/// Whether the Store's cache holds the content of `file`.
fn cached(opened: &Opened, snapshot: &BranchSnapshot, file: &File) -> bool {
    let resident = opened.service.store.ports(snapshot.scope).resident();
    let held = resident.cached_canonical_batch(&[file.content], usize::MAX);
    held.unwrap()[0].is_some()
}

/// Reads the files before `missing` one after the other, each right, over the
/// empty cache of a Store opened for it.
fn read_up_to(opened: &Opened, files: &[File], missing: usize, snapshot: &BranchSnapshot) {
    for (n, file) in files
        .iter()
        .enumerate()
        .take(missing)
        .skip(missing - BEFORE)
    {
        let answer = read(opened, snapshot, file);
        assert_eq!(answer.as_ref(), Ok(&file.bytes), "file {n}");
    }
}

/// Without `object`, which the file `missing` needs, the files before it read
/// as they do with it, and only its own read is refused.
fn check(
    store: &Store,
    files: &[File],
    missing: usize,
    object: ObjectId,
    snapshot: &BranchSnapshot,
) {
    let opened = store.open_sized("intact", SDK_CACHE_BYTES);
    read_up_to(&opened, files, missing, snapshot);
    assert!(
        cached(&opened, snapshot, &files[missing]),
        "the reads before file {missing} bring it"
    );
    opened.stop();

    remove_location(store, object);
    let opened = store.open_sized("damaged", SDK_CACHE_BYTES);
    read_up_to(&opened, files, missing, snapshot);
    assert_eq!(
        read(&opened, snapshot, &files[missing]),
        Err(ContentError::MissingObject)
    );
    opened.stop();
}

/// Fills `store` with the folder and lets Branch `work` rewrite one file.
fn filled(store: &mut Store) -> (Vec<File>, BranchSnapshot) {
    let source = store.dir.join("source");
    std::fs::create_dir_all(source.join("wide")).unwrap();
    for n in 0..FILES {
        std::fs::write(source.join(format!("wide/w{n:04}")), bytes(n)).unwrap();
    }
    store.init(&source, &mut |_, _| {});
    let opened = store.open_sized("filled", SDK_CACHE_BYTES);
    fork_work(&opened);
    let path = format!("/wide/w{REWRITTEN:04}");
    let new = ("bytes", SdkValue::Bytes(NEW.to_vec()));
    opened
        .call("file.write", vec![branch_arg(), path_arg(&path), new])
        .unwrap();
    let found = files(&opened);
    opened.stop();
    found
}

fn the_content_of_a_later_file_is_missing(mut store: Store) {
    let (files, snapshot) = filled(&mut store);
    let missing = FILES / 4;
    let content = files[missing].content;
    check(&store, &files, missing, content, &snapshot);
}

fn the_inode_leaf_of_the_later_files_is_missing(mut store: Store) {
    let (files, snapshot) = filled(&mut store);
    let rewritten = files.iter().find(|file| file.bytes == NEW).unwrap();
    let on_leaf = |file: &File| file.leaf == rewritten.leaf;
    let missing = files.iter().position(on_leaf).unwrap();
    check(&store, &files, missing, rewritten.leaf, &snapshot);
}

#[test]
fn sqlite_a_read_is_right_without_the_content_of_a_later_file() {
    the_content_of_a_later_file_is_missing(Store::sqlite("guessed-content-sqlite"));
}

#[test]
fn sqlite_a_read_is_right_without_the_inode_leaf_of_the_later_files() {
    the_inode_leaf_of_the_later_files_is_missing(Store::sqlite("guessed-leaf-sqlite"));
}

#[test]
fn postgresql_a_read_is_right_without_the_content_of_a_later_file() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("guessed_content") {
        the_content_of_a_later_file_is_missing(store);
    }
}

#[test]
fn postgresql_a_read_is_right_without_the_inode_leaf_of_the_later_files() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("guessed_leaf") {
        the_inode_leaf_of_the_later_files_is_missing(store);
    }
}
