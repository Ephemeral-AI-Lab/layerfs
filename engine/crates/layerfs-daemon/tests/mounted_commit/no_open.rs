//! Real kernel mounts without writeback: OPEN is answered once, with ENOSYS,
//! for the whole connection, and an opened file is held by the kernel's
//! lookup reference alone. A file with names in two folders, opened by one of
//! them and changed, truncated, unlinked and replaced by the other, and its
//! last name gone, must read, write and show what it does on a disk.
#![cfg(target_os = "linux")]
use crate::model::Flat;
use crate::mutating::opcodes;
use crate::rig::{root, Rig};
use layerfs_fuse::request::Opcode;
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
};

fn files(source: &Path) {
    for folder in ["a", "b"] {
        fs::create_dir(source.join(folder)).unwrap();
    }
    fs::write(source.join("a/x"), "the first text\n").unwrap();
    fs::hard_link(source.join("a/x"), source.join("b/y")).unwrap();
    fs::write(source.join("a/z"), "to be replaced\n").unwrap();
}
fn opened(path: &Path) -> File {
    let mut options = OpenOptions::new();
    options.read(true).write(true).open(path).unwrap()
}
fn held(file: &File) -> String {
    let mut bytes = [0; 64];
    let read = file.read_at(&mut bytes, 0).unwrap();
    let facts = file.metadata().unwrap();
    let text = String::from_utf8_lossy(&bytes[..read]).into_owned();
    format!("{text:?} {} bytes {} links", facts.len(), facts.nlink())
}
/// What a name shows: its facts by `stat` and its bytes by an open of its own.
fn named(root: &Path, name: &str) -> String {
    match fs::symlink_metadata(root.join(name)) {
        Ok(facts) => format!(
            "{:?} {} bytes {} links",
            fs::read_to_string(root.join(name)).unwrap(),
            facts.len(),
            facts.nlink()
        ),
        Err(error) => format!("{:?}", error.kind()),
    }
}
fn listed(root: &Path, folder: &str) -> Vec<String> {
    let entries = fs::read_dir(root.join(folder)).unwrap();
    let mut names: Vec<_> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}
/// The same steps on a mount and on a disk; `commit` runs between them.
fn story(root: &Path, commit: &dyn Fn()) -> Vec<String> {
    let mut seen = Vec::new();
    let mut look = |step: &str, file: &File| {
        seen.push(format!(
            "{step}: held {} x {} y {} z {} {:?} {:?}",
            held(file),
            named(root, "a/x"),
            named(root, "b/y"),
            named(root, "a/z"),
            listed(root, "a"),
            listed(root, "b")
        ));
    };
    let (x, y, z) = (root.join("a/x"), root.join("b/y"), root.join("a/z"));
    let first = opened(&x);
    look("opened by x", &first);
    opened(&y).write_all_at(b"THE OTHER NAME WROTE", 0).unwrap();
    look("written by y", &first);
    opened(&y).set_len(3).unwrap();
    look("truncated by y", &first);
    fs::write(&y, "a whole new text by y").unwrap();
    look("rewritten by y", &first);
    fs::remove_file(&y).unwrap();
    first.write_all_at(b"HELD", 0).unwrap();
    look("y unlinked", &first);
    commit();
    look("y unlinked, committed", &first);
    fs::hard_link(&x, &y).unwrap();
    fs::remove_file(&x).unwrap();
    first.write_all_at(b"MOVED TO Y", 10).unwrap();
    look("x unlinked, y linked", &first);
    fs::remove_file(&y).unwrap();
    first.write_all_at(b"NO NAME", 2).unwrap();
    look("no name", &first);
    first.set_len(6).unwrap();
    look("no name, truncated", &first);
    commit();
    first.write_all_at(b"after the commit", 4).unwrap();
    look("no name, committed", &first);
    let replaced = opened(&z);
    fs::hard_link(&z, &y).unwrap();
    fs::write(root.join("b/new"), "the new file").unwrap();
    fs::rename(root.join("b/new"), &z).unwrap();
    replaced.write_all_at(b"OLD", 0).unwrap();
    look("z replaced, y keeps it", &replaced);
    fs::remove_file(&y).unwrap();
    look("z replaced, no name", &replaced);
    commit();
    look("z replaced, committed", &replaced);
    look("the first one still", &first);
    seen
}

#[test]
fn a_file_with_names_in_two_folders_behaves_as_on_a_disk_without_open() {
    let rig = Rig::built("no-open-links", files);
    let ready = rig.mount(1);
    let disk = rig.fixture.directory.join("disk");
    fs::create_dir(&disk).unwrap();
    files(&disk);
    let expected = story(&disk, &|| {});
    let shown = story(root(&ready), &|| {
        rig.commit(ready.token).unwrap();
    });
    for (shown, expected) in shown.iter().zip(&expected) {
        assert_eq!(shown, expected);
    }
    let receipt = rig.unmount(&ready);
    let counts = opcodes(&receipt);
    let count = |opcode: Opcode| counts[opcode as usize];
    assert_eq!(count(Opcode::Open), 1, "{receipt}");
    assert_eq!(count(Opcode::Release), 0, "{receipt}");
    rig.finish();
}

/// Another Workspace changes the file by its other name; the descriptor shows
/// the merged file as its names do, and holds nothing in the engine.
#[test]
fn a_held_file_follows_a_merge_that_came_by_its_other_name() {
    let rig = Rig::built("no-open-merge", files);
    let (a, b) = (rig.mount(1), rig.mount(2));
    let first = opened(&root(&a).join("a/x"));
    assert_eq!(held(&first), "\"the first text\\n\" 15 bytes 2 links");
    assert_eq!(listed(root(&a), "b"), ["y"]);
    let open = rig.harness.engine_resources(a.token).open;
    assert_eq!(open.file_handles, 0, "{open:?}");

    fs::write(root(&b).join("b/y"), "changed in the other Workspace\n").unwrap();
    fs::hard_link(root(&b).join("b/y"), root(&b).join("b/third")).unwrap();
    rig.commit(b.token).unwrap();
    rig.commit(a.token).unwrap();
    let merged = "\"changed in the other Workspace\\n\" 31 bytes 3 links";
    assert_eq!(held(&first), merged);
    for name in ["a/x", "b/y", "b/third"] {
        assert_eq!(named(root(&a), name), merged, "{name}");
    }
    assert_eq!(listed(root(&a), "b"), ["third", "y"]);

    first.write_all_at(b"WRITTEN", 0).unwrap();
    let written = "\"WRITTEN in the other Workspace\\n\" 31 bytes 3 links";
    assert_eq!(named(root(&a), "b/third"), written);
    rig.commit(a.token).unwrap();
    rig.commit(b.token).unwrap();
    assert_eq!(named(root(&b), "a/x"), written);
    drop(first);
    // The merge gave the written file its own time: it is the next Commit's.
    rig.commit(a.token).unwrap();
    let flat: Flat = crate::rig::host(root(&a));
    assert_eq!(flat, crate::rig::host(root(&b)));
    rig.unmount(&a);
    rig.unmount(&b);
    rig.finish();
}

/// A remote hard link would put our still-open, unlinked serial back into
/// the namespace. The old descriptor and the merged name cannot share it.
#[test]
fn a_merged_link_waits_for_the_last_orphan_reference() {
    use layerfs_daemon::{store::CommitError, workspace::Failure};
    let rig = Rig::built("held-merged-link", |source| {
        fs::write(source.join("first"), "original").unwrap();
    });
    let (a, b) = (rig.mount(1), rig.mount(2));
    let old = opened(&root(&a).join("first"));
    fs::remove_file(root(&a).join("first")).unwrap();
    fs::write(root(&a).join("mine"), "keep me").unwrap();
    fs::hard_link(root(&b).join("first"), root(&b).join("alias")).unwrap();
    rig.commit(b.token).unwrap();
    match rig.commit(a.token) {
        Err(Failure::Commit(failed)) => {
            assert!(failed.published.is_none());
            assert!(
                matches!(failed.error, CommitError::LiveConflict { .. }),
                "{failed:?}"
            );
        }
        Ok(_) => panic!("installed a held orphan"),
        Err(other) => panic!("{other:?}"),
    }
    assert_eq!(fs::read(root(&a).join("mine")).unwrap(), b"keep me");
    old.write_all_at(b"detached", 0).unwrap();
    assert_eq!(held(&old), "\"detached\" 8 bytes 0 links");
    drop(old);
    // FORGET is asynchronous. Wait for the kernel to return its reference.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while rig.harness.engine_resources(a.token).open.orphan_files != 0 {
        assert!(std::time::Instant::now() < deadline, "missing FORGET");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    rig.commit(a.token).unwrap();
    assert_eq!(fs::read(root(&a).join("alias")).unwrap(), b"original");
    assert_eq!(fs::read(root(&a).join("mine")).unwrap(), b"keep me");
    rig.commit(b.token).unwrap();
    assert_eq!(fs::read(root(&b).join("mine")).unwrap(), b"keep me");
    rig.unmount(&a);
    rig.unmount(&b);
    rig.finish();
}
