//! #1322: `project.stats` refuses when its level walk meets an object it
//! cannot read ("An object read error is a refusal, not a partial answer",
//! `docs/architecture/api/sdk/project.md`), and below an undamaged sibling
//! it still counts in full. In a Store made for the test, the location row
//! of one object is removed, as `history_round_trips` `versions.rs` damages
//! a version: first a folder's directory root page, which the walk reads
//! in a chunk's root demand and lists from; then, on the same Store, an
//! inode tree leaf that one inode wave reads. Each refuses the count of
//! every path whose walk reaches it, never `complete: false` or a smaller
//! count. On SQLite, and on PostgreSQL (NOT_RUN without
//! `LAYERFS_TEST_POSTGRES_URL`).
use crate::rt;

use layerfs_content::{
    filesystem::tree::inode::read::{lookup, InodeReadWork},
    object::AuthenticatedObjects,
    ContentResult, ObjectId,
};
use layerfs_persistence::StoreSelection;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::{
    filesystem::{cache::Cached, root},
    lookup as project,
};
use rt::{path_arg as path, Store};
use std::cell::RefCell;

/// Folders below `/dirs`, each holding one file of its own name, so that
/// each has a directory root page of its own.
const DIRS: usize = 20;
/// Files in `/wide`: rows on several inode leaves (100 at most a leaf),
/// listed in one window and bound in one inode wave, the walk's last below
/// `/wide`. (A later chunk's root demand on the same call also fails once a
/// read has failed, so a damaged leaf in an earlier wave would refuse the
/// count even if the walk skipped that wave.)
const WIDE: usize = 250;

/// Records every object a read asks for, and reads it through `inner`.
struct Asked<'a> {
    inner: &'a dyn AuthenticatedObjects,
    ids: RefCell<Vec<ObjectId>>,
}

impl AuthenticatedObjects for Asked<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.ids.borrow_mut().extend_from_slice(ids);
        self.inner.read_canonical_batch(ids)
    }
}

/// The inode tree leaf that holds the row of `serial`: the last page its
/// lookup reads, below the tree's root page.
pub(crate) fn leaf(cached: &Cached, snap: &root::Snap, serial: u64) -> ObjectId {
    let asked = Asked {
        inner: cached,
        ids: RefCell::new(Vec::new()),
    };
    let row = lookup(
        &asked,
        snap.tree.table,
        serial,
        &mut InodeReadWork::default(),
    )
    .unwrap();
    assert!(row.is_some(), "the row of serial {serial}");
    let pages = asked.ids.into_inner();
    assert!(pages.len() >= 2, "a leaf below the root page: {pages:?}");
    *pages.last().unwrap()
}

/// The objects to damage, read on Branch `main` before any damage: the
/// directory root page of `/dirs/d07`, and an inode tree leaf that holds
/// rows of `/wide`'s files and none of the rows the counts that must still
/// answer read, nor `/wide`'s own: Init numbers the inodes in the order it
/// scans the source, so the leaf is chosen by what it holds, and the count
/// below `/wide` meets it in its walk, not in resolving `/wide`.
fn targets(store: &Store) -> (ObjectId, ObjectId) {
    let opened = store.open("targets");
    let found = {
        let service = &opened.service.store;
        let stack = project::project(service, rt::PROJECT).unwrap();
        let (reader, snap) = root::open(service, &stack, "main").unwrap();
        let cached = Cached::new(&reader).unwrap();
        let entry = |path: &str| cached.entry(snap.root, path).unwrap().expect(path);
        let folder = entry("/dirs/d07").value.content_root;
        let mut kept = vec![leaf(&cached, &snap, snap.tree.root_serial())];
        for path in [
            "/dirs",
            "/dirs/d06",
            "/dirs/d06/f06",
            "/ok",
            "/ok/inner",
            "/ok/inner/f",
            "/wide",
        ] {
            kept.push(leaf(&cached, &snap, entry(path).serial));
        }
        let wide = (0..WIDE)
            .map(|n| leaf(&cached, &snap, entry(&format!("/wide/w{n:04}")).serial))
            .find(|page| !kept.contains(page))
            .expect("a leaf of /wide's files that the other counts never read");
        (folder, wide)
    };
    opened.stop();
    found
}

/// The content root of the folder or file at `path`, on a new open.
pub fn content_root(store: &Store, path: &str) -> ObjectId {
    content(store, path).0
}

/// [`content_root`] with its canonical bytes.
pub fn content(store: &Store, path: &str) -> (ObjectId, Vec<u8>) {
    let opened = store.open("content");
    let found = {
        let service = &opened.service.store;
        let stack = project::project(service, rt::PROJECT).unwrap();
        let (reader, snap) = root::open(service, &stack, "main").unwrap();
        let cached = Cached::new(&reader).unwrap();
        let entry = cached.entry(snap.root, path).unwrap().expect(path);
        let id = entry.value.content_root;
        (id, cached.read_canonical(id).unwrap())
    };
    opened.stop();
    found
}

/// Removes the location row of `id` from the closed Store.
pub fn remove_location(store: &Store, id: ObjectId) {
    let id = id.as_bytes().to_vec();
    let removed = if let StoreSelection::Sqlite(config) = store.selection() {
        let file = rusqlite::Connection::open(&config.path).unwrap();
        // A damaged file keeps no rule of its own: other rows may name this one.
        file.pragma_update(None, "foreign_keys", false).unwrap();
        file.execute(
            "DELETE FROM object_location WHERE object_id = ?1",
            rusqlite::params![id],
        )
        .unwrap() as u64
    } else {
        let mut admin = postgres::Client::connect(&store.url, postgres::NoTls).unwrap();
        admin
            .batch_execute(&format!("SET search_path TO {}", store.schema))
            .unwrap();
        admin
            .execute("DELETE FROM object_location WHERE object_id = $1", &[&id])
            .unwrap()
    };
    assert_eq!(removed, 1, "the damaged object's location");
}

/// Below each of `refused` the count refuses; below each of `answered`
/// (a path, its folders and its files) it counts in full.
fn counts(store: &Store, tag: &str, refused: &[&str], answered: &[(&str, i64, i64)]) {
    let opened = store.open(tag);
    for at in refused {
        let answer = opened.call("project.stats", vec![path(at)]);
        assert!(answer.is_err(), "{tag} {at}: refused, not {answer:?}");
        println!("LEVEL_REFUSALS {tag} {at}: {}", answer.unwrap_err());
    }
    for &(at, directories, files) in answered {
        let stats = opened.call("project.stats", vec![path(at)]).unwrap();
        assert_eq!(
            stats.get("complete"),
            Some(&SdkValue::Bool(true)),
            "{tag} {at}: {stats:?}"
        );
        assert_eq!(
            (stats.get_int("directories"), stats.get_int("files")),
            (Some(directories), Some(files)),
            "{tag} {at}: {stats:?}"
        );
    }
    opened.stop();
}

fn check(mut store: Store) {
    let source = store.dir.join("source");
    for n in 0..DIRS {
        let folder = source.join(format!("dirs/d{n:02}"));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("f{n:02}")), b"x").unwrap();
    }
    std::fs::create_dir_all(source.join("wide")).unwrap();
    for n in 0..WIDE {
        std::fs::write(source.join(format!("wide/w{n:04}")), b"x").unwrap();
    }
    std::fs::create_dir_all(source.join("ok/inner")).unwrap();
    std::fs::write(source.join("ok/inner/f"), b"x").unwrap();
    store.init(&source, &mut |_, _| {});
    let (folder, leaf) = targets(&store);
    // Before any damage, the folders: `/dirs` and its own, `/wide`, `/ok`
    // and `/ok/inner`; the files: one in each of `/dirs`'s folders, those of
    // `/wide` and `/ok/inner/f`.
    counts(
        &store,
        "intact",
        &[],
        &[
            ("/", DIRS as i64 + 4, (DIRS + WIDE + 1) as i64),
            ("/dirs", DIRS as i64, DIRS as i64),
        ],
    );

    // A folder's root page: the walks below `/` and `/dirs` reach it.
    remove_location(&store, folder);
    counts(
        &store,
        "folder",
        &["/", "/dirs"],
        &[
            ("/dirs/d06", 0, 1),
            ("/dirs/d08", 0, 1),
            ("/wide", 0, WIDE as i64),
            ("/ok", 1, 1),
        ],
    );

    // An inode leaf of `/wide`'s rows: the walk below `/wide` reaches it.
    remove_location(&store, leaf);
    counts(
        &store,
        "leaf",
        &["/", "/wide"],
        &[("/dirs/d06", 0, 1), ("/ok", 1, 1)],
    );
}

#[test]
fn sqlite_a_damaged_folder_page_or_inode_leaf_refuses_the_count() {
    check(Store::sqlite("level-refusals-sqlite"));
}

#[test]
fn postgresql_a_damaged_folder_page_or_inode_leaf_refuses_the_count() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("level_refusals") {
        check(store);
    }
}
