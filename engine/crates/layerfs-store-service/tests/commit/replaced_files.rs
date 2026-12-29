//! The reads a Commit makes of the files a rebuild replaced (#414): the same
//! tree with every changed file unlinked and written again, as cargo or
//! `git checkout` leaves it, so each is a new inode offered the base file at
//! its path as a delta base (#88). On PostgreSQL those base files are
//! resolved together, a captured page at a time; on SQLite each is resolved
//! as its file is constructed. Both must save the same root.
//!
//! - `relink.setup`: `LARGE` files of about 1.5 MiB, each in chunks with a
//!   mapping of its own, added beside the project's small files.
//! - `relink.few`: `FEW` small files and four of the large ones replaced.
//! - `relink.many`: `CHANGED` other small files (more than one captured
//!   page) and every large one replaced.
//!
//! The Workspace reader's round trips are pinned for both: they follow the
//! captured pages, the height of the trees and the bytes of the replaced
//! files, not their number.
use super::batched_base_files::{
    content, measure, on_postgresql, on_sqlite, path, pinned, Measured, Opened, CHANGED,
};
use layerfs_content::{
    filesystem::{PathName, SymlinkTarget},
    object::{codec::encode_bytes_object, inode_leaf::InodeKind},
    FinalizedObject, ObjectRole,
};
use layerfs_history::BranchId;
use layerfs_persistence::StoreSelection;
use layerfs_store_service::filesystem::change::mutation::Mutation;
use layerfs_store_service::store::CommitOptions;
use layerfs_vfs::Operation;
use std::path::Path;

const LARGE: usize = 40;
const LARGE_BYTES: usize = 1_500_000;
const FEW: usize = 60;

/// Root and [objects saved, reused, FULL, PREFIX, packs, stored bytes] of each
/// Commit, the same with and without the batched reads.
const SAVED: &[(&str, &str, [u64; 6])] = &[
    (
        "relink.setup",
        "b2c535bf8bb0d2aebcec64b8b5aa3598e968f0a546ed065d1ea4f9d0d4903c58",
        [3_375, 0, 3_371, 4, 264, 63_380_933],
    ),
    (
        "relink.few",
        "0d36dd6f5ed418e7ed14c414d716051a35d4d253a4be273cfea1c6c0658ea8e1",
        [88, 307, 10, 78, 3, 7_061],
    ),
    (
        "relink.many",
        "2baa5ad68bfb56e36afd5cba5c5f129fdf9b5c5197c2068f7b23d725baf1ac4d",
        [1_360, 3_242, 162, 1_198, 7, 98_131],
    ),
];
/// The PostgreSQL Workspace reader's [round trips, statements] and
/// [object, length] demands. Read one file at a time, the same Commits
/// took 8 and 121 round trips for [68, 64] and [1,180, 1,140] demands.
const READS: &[(&str, [u64; 2], [u64; 2])] = &[
    ("relink.setup", [0, 0], [0, 0]),
    ("relink.few", [2, 2], [2, 1]),
    ("relink.many", [6, 6], [3, 2]),
];

fn large_path(index: usize) -> String {
    format!("/d{}/large{index}.bin", index % 7)
}

/// Incompressible bytes fixed by `index`; version 1 differs from version 0 by
/// some bytes inserted at a third of it, so most chunks repeat at a shift.
fn large(index: usize, version: usize) -> Vec<u8> {
    let mut state = (index as u64 + 1_000_003).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut bytes: Vec<u8> = (0..LARGE_BYTES + index * 4_096)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    if version != 0 {
        let at = bytes.len() / 3;
        bytes.splice(at..at, format!("version {version} of {index}").into_bytes());
    }
    bytes
}

/// Unlinks `path` and writes `bytes` there: a new inode.
fn replace(m: &mut Mutation<'_>, path: &str, bytes: &[u8]) {
    let before = m.resolve(path).unwrap().serial;
    let (parent, name) = path.rsplit_once('/').unwrap();
    let parent = m.resolve(parent).unwrap().serial;
    m.apply(Operation::Unlink {
        parent,
        name: PathName::new(name).unwrap(),
    })
    .unwrap();
    m.write(path, bytes, None).unwrap();
    assert_ne!(m.resolve(path).unwrap().serial, before, "a new inode");
}

fn small(index: usize) -> Vec<u8> {
    let mut bytes = content(index);
    bytes[100..109].copy_from_slice(format!("NEW{index:06}").as_bytes());
    bytes
}

fn relink(dir: &Path, selection: &dyn Fn() -> StoreSelection, branch: BranchId) -> Vec<Measured> {
    let mut out = Vec::new();
    {
        let opened = Opened::open(dir, selection(), "a");
        let workspace = opened.bind(1, branch);
        let mut m = pinned(&workspace);
        for index in 0..LARGE {
            m.write(&large_path(index), &large(index, 0), None).unwrap();
        }
        m.finish().unwrap();
        measure(&opened, &workspace, "relink.setup", &mut out);
        opened.unmount(workspace);
        opened.stop();
    }
    // Each relink starts from a fresh open: no page of the base is cached
    // but those its own changes read.
    let relinks = [
        ("relink.few", 0..FEW, 0..4),
        ("relink.many", FEW..FEW + CHANGED, 0..LARGE),
    ];
    for (n, (scenario, smalls, larges)) in relinks.into_iter().enumerate() {
        let opened = Opened::open(dir, selection(), scenario);
        let workspace = opened.bind(2 + n as u8, branch);
        let mut m = pinned(&workspace);
        for index in smalls.clone() {
            replace(&mut m, &path(index), &small(index));
        }
        for index in larges.clone() {
            replace(&mut m, &large_path(index), &large(index, n + 1));
        }
        m.finish().unwrap();
        measure(&opened, &workspace, scenario, &mut out);
        opened.unmount(workspace);
        opened.stop();
    }
    // Every replaced file reads back from a fresh open.
    let opened = Opened::open(dir, selection(), "check");
    let workspace = opened.bind(9, branch);
    let m = pinned(&workspace);
    for index in (0..FEW + CHANGED).step_by(97) {
        let serial = m.resolve(&path(index)).unwrap().serial;
        assert_eq!(m.read(serial, 0, 64 * 1024).unwrap(), small(index));
    }
    for index in 0..LARGE {
        let serial = m.resolve(&large_path(index)).unwrap().serial;
        let mut bytes = Vec::new();
        loop {
            let piece = m.read(serial, bytes.len() as u64, 128 * 1024).unwrap();
            if piece.is_empty() {
                break;
            }
            bytes.extend_from_slice(&piece);
        }
        assert!(bytes == large(index, 2), "large file {index}");
    }
    m.finish().unwrap();
    opened.unmount(workspace);
    opened.stop();
    out
}

fn check_saved(backend: &str, measured: &[Measured]) {
    let saved: Vec<_> = measured
        .iter()
        .map(|m| (m.scenario, m.root.as_str(), m.saved))
        .collect();
    assert_eq!(saved, SAVED, "{backend}: root and saved objects");
}

#[test]
fn sqlite_replaced_files_save_the_pinned_tree() {
    check_saved("sqlite", &on_sqlite("sqlite-replaced", relink));
}

#[test]
fn postgresql_replaced_files_are_read_together() {
    if let Some(measured) = on_postgresql("postgresql-replaced", "replaced", relink) {
        let reads: Vec<_> = measured
            .iter()
            .map(|m| (m.scenario, [m.workspace[1], m.workspace[2]], m.demands))
            .collect();
        println!("REPLACED_READS {reads:?}");
        check_saved("postgresql", &measured);
        assert_eq!(reads, READS, "round trips, statements and demands");
    }
}

/// The object a small file of `bytes` is stored as.
fn stored_id(bytes: &[u8]) -> Vec<u8> {
    let mut value = b"LFS5SML\0\0\x01".to_vec();
    value.extend_from_slice(bytes);
    let object = FinalizedObject::new(ObjectRole::WholeFile, encode_bytes_object(&value).unwrap());
    object.unwrap().id().as_bytes().to_vec()
}

/// Commits `path` replaced by `bytes`, `harm` done to the Store between the
/// two, and what a fresh open then reads there.
fn replaced(
    dir: &Path,
    selection: &dyn Fn() -> StoreSelection,
    branch: BranchId,
    (n, path): (u8, &str),
    bytes: &[u8],
    harm: &mut dyn FnMut(),
) -> (Result<(), String>, Result<Vec<u8>, String>) {
    let opened = Opened::open(dir, selection(), &format!("damage{n}"));
    let workspace = opened.bind(20 + n, branch);
    let mut m = pinned(&workspace);
    replace(&mut m, path, bytes);
    m.finish().unwrap();
    harm();
    let options = CommitOptions {
        caller: None,
        force: false,
        message: None,
        expected: None,
        writeback: false,
    };
    let committed = workspace.commit_captured(&options);
    let committed = committed.map(drop).map_err(|failure| failure.to_string());
    opened.unmount(workspace);
    opened.stop();
    let opened = Opened::open(dir, selection(), &format!("read{n}"));
    let workspace = opened.bind(40 + n, branch);
    let m = pinned(&workspace);
    let read = m
        .resolve(path)
        .and_then(|found| m.read(found.serial, 0, 64 * 1024));
    let read = read.map_err(|failure| format!("{failure:?}"));
    m.finish().unwrap();
    opened.unmount(workspace);
    opened.stop();
    (committed, read)
}

/// The earlier version of a replaced file is read before the file is built,
/// a small one too: found lost or damaged, it refuses the Commit, whether the
/// new bytes are the same or others.
fn damaged(dir: &Path, selection: &dyn Fn() -> StoreSelection, branch: BranchId) -> Vec<Measured> {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").unwrap();
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let schema = format!("lfs810_f5_damaged_{}", std::process::id());
    // A published pack is immutable: the test lifts that for its session.
    admin
        .batch_execute(&format!(
            "SET search_path TO {schema}; SET session_replication_role = replica"
        ))
        .unwrap();

    // Damaged: the pack keeps its length and directory, no other byte.
    let index = 2 * CHANGED;
    let row = admin
        .query_one(
            "SELECT p.pack_id, p.body FROM pack p JOIN object_location o USING (pack_id) \
             WHERE o.object_id = $1",
            &[&stored_id(&content(index))],
        )
        .unwrap();
    let (pack, body): (i64, Vec<u8>) = (row.get(0), row.get(1));
    for (n, bytes, same) in [(0, small(index), false), (1, content(index), true)] {
        let (committed, read) = replaced(
            dir,
            selection,
            branch,
            (n, &path(index)),
            &bytes,
            &mut || {
                let changed = admin.execute(
                    "UPDATE pack SET body = directory || decode(repeat('ff', \
                     (length - octet_length(directory))::int), 'hex') WHERE pack_id = $1",
                    &[&pack],
                );
                assert_eq!(changed.unwrap(), 1, "the damaged version's pack");
            },
        );
        println!(
            "DAMAGED same bytes {same}: {committed:?}, read ok {}",
            read.is_ok()
        );
        // The same bytes would else keep the damaged object and be answered
        // as committed, however good the bytes just written.
        let refusal = committed.expect_err("a damaged earlier version");
        assert!(
            refusal.contains("Integrity"),
            "same bytes {same}: {refusal}"
        );
        assert!(read.is_err(), "a read refuses the damaged version");
        let restored = admin.execute(
            "UPDATE pack SET body = $2 WHERE pack_id = $1",
            &[&pack, &body],
        );
        assert_eq!(restored.unwrap(), 1);
    }

    // The catalogue's length alone is wrong, from before the Workspace opens:
    // written again with the same bytes, then with others.
    for (n, index, same) in [(3, 2 * CHANGED + 3, true), (5, 2 * CHANGED + 9, false)] {
        let long = stored_id(&content(index));
        let changed = admin.execute(
            "UPDATE object_location SET canonical_length = canonical_length + 1 \
             WHERE object_id = $1",
            &[&long],
        );
        assert_eq!(changed.unwrap(), 1, "the version's catalogue length");
        let mut bytes = content(index);
        if !same {
            bytes[20] ^= 1;
        }
        let (committed, read) = replaced(
            dir,
            selection,
            branch,
            (n, &path(index)),
            &bytes,
            &mut || {},
        );
        println!(
            "DAMAGED length, same bytes {same}: {committed:?}, read ok {}",
            read == Ok(bytes)
        );
        // Every read of a stored object compares the two lengths.
        let refusal = committed.expect_err("a catalogue length its body does not have");
        assert!(refusal.contains("stored record length"), "{refusal}");
        let restored = admin.execute(
            "UPDATE object_location SET canonical_length = canonical_length - 1 \
             WHERE object_id = $1",
            &[&long],
        );
        assert_eq!(restored.unwrap(), 1);
    }

    // Lost after the Workspace opened, and written again with the same bytes.
    // This open remembers where the object was and still reads it, so the
    // Save stores it anew. `after_its_commit` is the one that must ask.
    let index = 2 * CHANGED + 6;
    let again = stored_id(&content(index));
    let (committed, read) = replaced(
        dir,
        selection,
        branch,
        (4, &path(index)),
        &content(index),
        &mut || {
            let removed = admin.execute(
                "DELETE FROM object_location WHERE object_id = $1",
                &[&again],
            );
            assert_eq!(removed.unwrap(), 1, "the lost version's location");
        },
    );
    println!(
        "DAMAGED lost, same bytes: {committed:?}, read ok {}",
        read.is_ok()
    );
    committed.unwrap();
    assert!(read == Ok(content(index)), "{:?}", read.map(|b| b.len()));

    // Lost, and other bytes written.
    let lost = stored_id(&content(0));
    let (committed, read) = replaced(
        dir,
        selection,
        branch,
        (2, &path(0)),
        &small(0),
        &mut || {
            let removed =
                admin.execute("DELETE FROM object_location WHERE object_id = $1", &[&lost]);
            assert_eq!(removed.unwrap(), 1, "the lost version's location");
        },
    );
    println!("DAMAGED lost: {committed:?}, read ok {}", read.is_ok());
    let refusal = committed.expect_err("a lost earlier version");
    assert!(refusal.contains("ObjectMissing"), "{refusal}");
    assert!(read.is_err(), "the Branch keeps the version it had");

    for (n, how) in (6..).zip([
        "same bytes",
        "other bytes",
        "renamed away",
        "damaged, same bytes",
        "damaged, other bytes",
    ]) {
        after_its_commit(dir, selection, branch, &mut admin, (n, how));
    }
    Vec::new()
}

/// The version lost is one this open committed: its length is remembered and
/// its place is not. Written again, with the same bytes or others, or its file
/// renamed away first, the Commit is refused. The Save would else store the
/// new file against the lost object, which its list of similar files still
/// places, and the file could not be read. So it would where the version is
/// damaged: it tries the file with the length it remembers.
fn after_its_commit(
    dir: &Path,
    selection: &dyn Fn() -> StoreSelection,
    branch: BranchId,
    admin: &mut postgres::Client,
    (n, how): (u8, &str),
) {
    let index = 2 * CHANGED + 4 + usize::from(n);
    let (at, moved) = (path(index), format!("{}.before", path(index)));
    let mut first = content(index);
    first.reverse();
    let mut next = first.clone();
    if !how.ends_with("same bytes") {
        next[100..109].copy_from_slice(b"NEW BYTES");
    }
    let opened = Opened::open(dir, selection(), &format!("kept{n}"));
    let workspace = opened.bind(20 + n, branch);
    let commit = |change: &dyn Fn(&mut Mutation<'_>)| {
        let mut m = pinned(&workspace);
        change(&mut m);
        m.finish().unwrap();
        let options = CommitOptions {
            caller: None,
            force: false,
            message: None,
            expected: None,
            writeback: false,
        };
        let committed = workspace.commit_captured(&options);
        committed.map(drop).map_err(|failure| failure.to_string())
    };
    commit(&|m| replace(m, &at, &first)).unwrap();
    let (statement, cause) = if how.starts_with("damaged") {
        (
            "UPDATE object_location SET canonical_length = canonical_length + 1 \
             WHERE object_id = $1",
            "stored record length",
        )
    } else {
        (
            "DELETE FROM object_location WHERE object_id = $1",
            "ObjectMissing",
        )
    };
    let changed = admin.execute(statement, &[&stored_id(&first)]);
    assert_eq!(changed.unwrap(), 1, "the version's row");
    let committed = commit(&|m| match how {
        "renamed away" => {
            rename_over(m, &at, &moved);
            m.write(&at, &next, None).unwrap();
        }
        _ => replace(m, &at, &next),
    });
    println!("DAMAGED after its Commit, {how}: {committed:?}");
    let refusal = committed.expect_err(how);
    assert!(refusal.contains(cause), "{how}: {refusal}");
    opened.unmount(workspace);
    opened.stop();
}

#[test]
fn postgresql_a_lost_or_damaged_earlier_version_refuses_the_commit() {
    on_postgresql("postgresql-damaged", "damaged", damaged);
}

/// What one path of the kinds project holds.
#[derive(Clone, Debug, PartialEq)]
enum Held {
    Dir,
    Link(&'static str),
    File(Vec<u8>),
}

fn unlink(m: &mut Mutation<'_>, path: &str) {
    let (parent, name) = m.parent(path).unwrap();
    m.apply(Operation::Unlink { parent, name }).unwrap();
}
fn rmdir(m: &mut Mutation<'_>, path: &str) {
    let (parent, name) = m.parent(path).unwrap();
    m.apply(Operation::Rmdir { parent, name }).unwrap();
}
fn symlink(m: &mut Mutation<'_>, path: &str, to: &str) {
    let (parent, name) = m.parent(path).unwrap();
    let target = SymlinkTarget::new(to.as_bytes().to_vec()).unwrap();
    m.apply(Operation::Symlink {
        parent,
        name,
        target,
    })
    .unwrap();
}
fn link(m: &mut Mutation<'_>, from: &str, path: &str) {
    let serial = m.resolve(from).unwrap().serial;
    let (parent, name) = m.parent(path).unwrap();
    m.apply(Operation::Link {
        serial,
        parent,
        name,
    })
    .unwrap();
}
fn rename_over(m: &mut Mutation<'_>, from: &str, to: &str) {
    let (parent, name) = m.parent(from).unwrap();
    let (new_parent, new_name) = m.parent(to).unwrap();
    m.apply(Operation::Rename {
        parent,
        name,
        new_parent,
        new_name,
        replace: true,
        destination_path: None,
    })
    .unwrap();
}

/// The tree the changes start from. `L` files are chunked, so their earlier
/// version's root and mapping are read; the others are whole.
fn kinds_before(m: &mut Mutation<'_>) {
    for dir in ["/k/dir", "/k/gone"] {
        m.mkdir(dir, None).unwrap();
    }
    let files = [
        ("/k/file", content(0)),
        ("/k/file.L", large(200, 0)),
        ("/k/dir/in", content(1)),
        ("/k/dir/in.L", large(201, 0)),
        // Two files of the same bytes: one root.
        ("/k/twin1.L", large(202, 0)),
        ("/k/twin2.L", large(202, 0)),
        ("/k/hard1", content(3)),
        ("/k/hard1.L", large(203, 0)),
        ("/k/over", content(4)),
        ("/k/over.L", large(204, 0)),
        ("/k/moved.L", large(205, 0)),
        ("/k/tolink", content(6)),
        ("/k/gone/x", content(7)),
        ("/k/gone/x.L", large(207, 0)),
    ];
    for (path, bytes) in files {
        m.write(path, &bytes, None).unwrap();
    }
    link(m, "/k/hard1", "/k/hard2");
    link(m, "/k/hard1.L", "/k/hard2.L");
    symlink(m, "/k/link", "file");
    symlink(m, "/k/link.L", "file.L");
}

/// Every way a path can hold something else than before in one Commit.
fn kinds_turned(m: &mut Mutation<'_>) -> Vec<(&'static str, Held)> {
    use Held::{Dir, File, Link};
    let mut held = Vec::new();
    let mut write = |m: &mut Mutation<'_>, path: &'static str, bytes: Vec<u8>| {
        m.write(path, &bytes, None).unwrap();
        held.push((path, File(bytes)));
    };
    // A file becomes a directory that holds a file.
    for path in ["/k/file", "/k/file.L"] {
        unlink(m, path);
        m.mkdir(path, None).unwrap();
    }
    write(m, "/k/file/in", small(0));
    write(m, "/k/file.L/in.L", large(200, 1));
    // A directory becomes a file.
    unlink(m, "/k/dir/in");
    unlink(m, "/k/dir/in.L");
    rmdir(m, "/k/dir");
    write(m, "/k/dir", large(201, 1));
    // A symlink becomes a file.
    unlink(m, "/k/link");
    unlink(m, "/k/link.L");
    write(m, "/k/link", small(2));
    write(m, "/k/link.L", large(200, 2));
    // Two files with one earlier root, each unlinked and created.
    for (path, version) in [("/k/twin1.L", 1), ("/k/twin2.L", 2)] {
        unlink(m, path);
        write(m, path, large(202, version));
    }
    // Both names of a hardlink: one earlier inode, two new files; and one
    // new file under both.
    for (path, version) in [("/k/hard1.L", 1), ("/k/hard2.L", 2)] {
        unlink(m, path);
        write(m, path, large(203, version));
    }
    unlink(m, "/k/hard1");
    unlink(m, "/k/hard2");
    write(m, "/k/hard1", small(3));
    link(m, "/k/hard1", "/k/hard2");
    // An atomic save: written apart, renamed over.
    for (path, bytes) in [("/k/over", small(4)), ("/k/over.L", large(204, 1))] {
        m.write("/k/tmp", &bytes, None).unwrap();
        rename_over(m, "/k/tmp", path);
        write(m, path, bytes);
    }
    // A base file renamed over another, its own name taken by a new file.
    rename_over(m, "/k/moved.L", "/k/gone/x");
    write(m, "/k/moved.L", large(205, 1));
    // A directory removed and made again: its names' parent is new.
    unlink(m, "/k/gone/x");
    unlink(m, "/k/gone/x.L");
    rmdir(m, "/k/gone");
    m.mkdir("/k/gone", None).unwrap();
    write(m, "/k/gone/x", small(7));
    write(m, "/k/gone/x.L", large(207, 1));
    // A file becomes a symlink.
    unlink(m, "/k/tolink");
    symlink(m, "/k/tolink", "over");
    let hard = File(small(3));
    held.extend([
        ("/k/hard2", hard),
        ("/k/tolink", Link("over")),
        ("/k/file", Dir),
        ("/k/file.L", Dir),
        ("/k/gone", Dir),
    ]);
    held
}

/// Each path that turned, turned again.
fn kinds_back(m: &mut Mutation<'_>) -> Vec<(&'static str, Held)> {
    unlink(m, "/k/file/in");
    rmdir(m, "/k/file");
    unlink(m, "/k/file.L/in.L");
    rmdir(m, "/k/file.L");
    unlink(m, "/k/dir");
    m.mkdir("/k/dir", None).unwrap();
    unlink(m, "/k/link");
    symlink(m, "/k/link", "file");
    unlink(m, "/k/tolink");
    let files = [
        ("/k/file", content(0)),
        ("/k/file.L", large(200, 3)),
        ("/k/dir/in.L", large(201, 2)),
        ("/k/tolink", large(206, 1)),
    ];
    let mut held = vec![("/k/dir", Held::Dir), ("/k/link", Held::Link("file"))];
    for (path, bytes) in files {
        m.write(path, &bytes, None).unwrap();
        held.push((path, Held::File(bytes)));
    }
    held
}

fn holds(m: &Mutation<'_>, path: &str, want: &Held) {
    let found = m.resolve(path).unwrap();
    match want {
        Held::Dir => assert_eq!(found.kind, InodeKind::Directory, "{path}"),
        Held::Link(to) => assert_eq!(
            (found.kind, found.logical_len),
            (InodeKind::Symlink, to.len() as u64),
            "{path}"
        ),
        Held::File(want) => {
            assert_eq!(found.kind, InodeKind::RegularFile, "{path}");
            let mut bytes = Vec::new();
            while bytes.len() < want.len() {
                let piece = m.read(found.serial, bytes.len() as u64, 128 * 1024);
                let piece = piece.unwrap();
                assert!(!piece.is_empty(), "{path}: ends at {}", bytes.len());
                bytes.extend_from_slice(&piece);
            }
            assert!(bytes == *want, "{path}: committed bytes");
        }
    }
}

type Step = fn(&mut Mutation<'_>) -> Vec<(&'static str, Held)>;

fn kinds(dir: &Path, selection: &dyn Fn() -> StoreSelection, branch: BranchId) -> Vec<Measured> {
    let mut out = Vec::new();
    let steps: [(&str, Step); 3] = [
        ("kinds.before", |m| {
            kinds_before(m);
            Vec::new()
        }),
        ("kinds.turned", kinds_turned),
        ("kinds.back", kinds_back),
    ];
    for (n, (scenario, step)) in steps.into_iter().enumerate() {
        let n = n as u8;
        let opened = Opened::open(dir, selection(), scenario);
        let workspace = opened.bind(60 + n, branch);
        let mut m = pinned(&workspace);
        let held = step(&mut m);
        m.finish().unwrap();
        measure(&opened, &workspace, scenario, &mut out);
        opened.unmount(workspace);
        opened.stop();
        // Everything comes from the Commit.
        let opened = Opened::open(dir, selection(), &format!("held{n}"));
        let workspace = opened.bind(70 + n, branch);
        let m = pinned(&workspace);
        for (path, want) in &held {
            holds(&m, path, want);
        }
        m.finish().unwrap();
        opened.unmount(workspace);
        opened.stop();
    }
    out
}

/// A path whose kind changed offers no earlier version, whatever it held,
/// and the names and inodes a page's lookups share keep their own answers:
/// read together (PostgreSQL) or one at a time (SQLite), the Commits are the
/// same.
#[test]
fn a_path_of_another_kind_a_rename_over_and_hardlinks_commit_alike() {
    // Objects saved and reused, FULL and PREFIX records. How many packs
    // hold them is the backend's own: the first Commit's differ already.
    let saved = |measured: &[Measured]| -> Vec<_> {
        let of = |m: &Measured| (m.scenario, m.root.clone(), m.saved[..4].to_vec());
        measured.iter().map(of).collect()
    };
    let alone = saved(&on_sqlite("sqlite-kinds", kinds));
    println!("KINDS {alone:?}");
    if let Some(together) = on_postgresql("postgresql-kinds", "kinds", kinds) {
        assert_eq!(saved(&together), alone);
        let reads: Vec<_> = together
            .iter()
            .map(|m| (m.workspace[1], m.demands, m.saved[4]))
            .collect();
        println!("KINDS_READS {reads:?}");
        // One batch for a page's files, not one a file; a Commit with no
        // file where a file was reads nothing. Last, the packs.
        let want = [(0, [0, 0], 69), (2, [2, 1], 3), (0, [0, 0], 11)];
        assert_eq!(reads, want, "reader round trips, demands and packs");
    }
}

/// Every file written again with the bytes it had. Imported files have no
/// digest on record, so each is built and comes out equal to its earlier
/// version, which was read first: a batch a page here, one at a time a file.
fn identical(
    dir: &Path,
    selection: &dyn Fn() -> StoreSelection,
    branch: BranchId,
) -> Vec<Measured> {
    let mut out = Vec::new();
    let opened = Opened::open(dir, selection(), "identical");
    let workspace = opened.bind(80, branch);
    let mut m = pinned(&workspace);
    for index in 0..CHANGED {
        replace(&mut m, &path(index), &content(index));
    }
    m.finish().unwrap();
    measure(&opened, &workspace, "identical", &mut out);
    opened.unmount(workspace);
    opened.stop();
    out
}

#[test]
fn files_replaced_by_the_same_bytes_are_read_in_batches() {
    let saved = |m: &Measured| (m.root.clone(), m.saved[..4].to_vec(), m.saved[5]);
    let alone = on_sqlite("sqlite-identical", identical);
    println!("IDENTICAL {:?} {:?}", saved(&alone[0]), alone[0].demands);
    if let Some(together) = on_postgresql("postgresql-identical", "identical", identical) {
        let [one] = &together[..] else {
            panic!("one Commit")
        };
        println!("IDENTICAL_READS {:?} {:?}", one.workspace, one.demands);
        assert_eq!(saved(one), saved(&alone[0]));
        assert_eq!(one.demands, [2, 2], "a batch and a length demand a page");
        assert!(one.workspace[1] <= 4, "{:?}", one.workspace);
    }
}
