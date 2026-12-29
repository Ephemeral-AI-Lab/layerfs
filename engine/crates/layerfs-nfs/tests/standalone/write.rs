//! A writable Workspace served over loopback NFSv3: every changing
//! procedure and its error statuses, the publication-ticket contract (each
//! ticket released only after its reply was received, contended serial
//! reservations), the export's own handling of client silly renames and
//! AppleDouble names, and a product Commit whose tree equals what the same
//! operations made of a host directory.
#[allow(dead_code)]
#[path = "../support/client.rs"]
mod client;
#[allow(dead_code)]
#[path = "../support/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "../support/spy.rs"]
mod spy;
#[allow(dead_code)]
#[path = "../support/tree.rs"]
mod tree;
use client::{
    Client, How, Set, ACCES, EXIST, INVAL, ISDIR, JUKEBOX, NAMETOOLONG, NOENT, NOTDIR, NOTEMPTY,
    NOTSUPP, NOT_SYNC, OK, PERM, STALE,
};
use layerfs_daemon::Mounted;
use std::{
    fs,
    net::TcpListener,
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

const UID: u32 = 501;
const GID: u32 = 20;
const FILE_SYNC: u32 = 2;
const NOSPC: u32 = 28;
const LINUX_SILLY: &[u8] = b".nfs00000000000012ab00000001";
const MAC_SILLY: &[u8] = b".nfs.20051025.b896";

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-w{}-{label}", std::process::id()))
}
fn source(root: &Path) {
    fs::create_dir_all(root.join("src/nested")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("README.md"), b"# fixture\nhello nfs\n").unwrap();
    fs::write(root.join("src/lib.rs"), b"pub fn answer() -> u32 { 42 }\n").unwrap();
    fs::write(root.join("src/nested/deep.txt"), b"deep\n").unwrap();
    fs::write(root.join("docs/guide.md"), b"guide\n").unwrap();
    fs::hard_link(root.join("src/lib.rs"), root.join("src/alias.rs")).unwrap();
    std::os::unix::fs::symlink("src/lib.rs", root.join("link")).unwrap();
    fs::write(root.join("run.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
}
fn pattern(seed: u32, length: usize) -> Vec<u8> {
    (0..length)
        .map(|n| (n as u32).wrapping_mul(31).wrapping_add(seed * 97) as u8)
        .collect()
}
/// The files an export spilled into `dir`, and their bytes.
fn spilled(dir: &Path) -> (usize, u64) {
    let files: Vec<u64> = (fs::read_dir(dir).into_iter().flatten().flatten())
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .collect();
    (files.len(), files.iter().sum())
}

#[test]
fn every_changing_procedure_and_its_statuses() {
    let base = temp("procedures");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");

    // CREATE: UNCHECKED, GUARDED over an existing name, UNCHECKED again.
    let made = c.touch(&root, b"new.txt", 0o640).unwrap();
    assert_eq!(
        (made.attr.kind, made.attr.mode, made.attr.size),
        (1, 0o640, 0)
    );
    assert_eq!((made.attr.uid, made.attr.gid), (UID, GID));
    assert!(made.directory.before.is_some() && made.directory.after.is_some());
    let guarded = How::Guarded(Set::default());
    assert_eq!(c.create(&root, b"new.txt", guarded).map(|_| ()), Err(EXIST));
    let again = c.touch(&root, b"new.txt", 0o600).unwrap();
    assert_eq!(again.attr.fileid, made.attr.fileid);
    assert_eq!(
        again.attr.mode, 0o640,
        "UNCHECKED keeps an existing file's mode"
    );
    let file = made.handle.clone();

    // WRITE: FILE_SYNC with this export's verifier; a hole reads as zeros;
    // a call larger than one engine window is split and fully written.
    let (count, committed, verifier, wcc) = c.write(&file, 0, b"hello").unwrap();
    assert_eq!(
        (count, committed, verifier),
        (5, FILE_SYNC, server.verifier())
    );
    assert_eq!(wcc.after.unwrap().size, 5);
    let big = pattern(1, 300_000);
    let (count, _, _, wcc) = c.write(&file, 10, &big).unwrap();
    assert_eq!(count as usize, big.len());
    assert_eq!(wcc.after.unwrap().size, 300_010);
    let mut expected = b"hello\0\0\0\0\0".to_vec();
    expected.extend_from_slice(&big);
    assert_eq!(c.read_all(&file, 128 * 1024), expected);
    assert_eq!(c.commit(&file), Ok(server.verifier()));

    // SETATTR: truncate, mode, client mtime, owner no-op and refusal, guard.
    let set = |size, mode| Set {
        size,
        mode,
        ..Set::default()
    };
    let after = c
        .setattr(&file, set(Some(3), None), None)
        .unwrap()
        .after
        .unwrap();
    assert_eq!(after.size, 3);
    assert_eq!(c.read_all(&file, 4096), b"hel");
    let after = c
        .setattr(&file, set(None, Some(0o600)), None)
        .unwrap()
        .after
        .unwrap();
    assert_eq!(after.mode, 0o600);
    let stamp = Set {
        mtime: Some(Some((1_000_000_000, 5))),
        ..Set::default()
    };
    let after = c.setattr(&file, stamp, None).unwrap().after.unwrap();
    assert_eq!(after.mtime, (1_000_000_000, 5));
    let same = Set {
        uid: Some(UID),
        gid: Some(GID),
        ..Set::default()
    };
    assert!(
        c.setattr(&file, same, None).is_ok(),
        "chown to the same identity"
    );
    let other = Set {
        uid: Some(0),
        ..Set::default()
    };
    assert_eq!(
        c.setattr(&file, other, None).map(|_| ()).unwrap_err().0,
        PERM
    );
    let wrong = c.setattr(&file, set(Some(1), None), Some((7, 7)));
    assert_eq!(wrong.map(|_| ()).unwrap_err().0, NOT_SYNC);
    assert_eq!(
        c.getattr(&file).unwrap().size,
        3,
        "a failed guard changes nothing"
    );
    let right = c.setattr(&file, set(Some(1), None), Some(after.mtime));
    assert_eq!(right.unwrap().after.unwrap().size, 1);

    // MKDIR, SYMLINK, MKNOD.
    let dir = c.mkdir(&root, b"d", 0o750).unwrap();
    assert_eq!(
        (dir.attr.kind, dir.attr.mode, dir.attr.nlink),
        (2, 0o750, 1)
    );
    assert_eq!(c.mkdir(&root, b"d", 0o750).map(|_| ()), Err(EXIST));
    let (_, up) = c.lookup(&dir.handle, b"..").unwrap();
    assert_eq!(up.fileid, c.getattr(&root).unwrap().fileid);
    let link = c.symlink(&root, b"s", b"new.txt").unwrap();
    assert_eq!(link.attr.kind, 5);
    assert_eq!(c.readlink(&link.handle).unwrap(), b"new.txt");
    let long = vec![b'x'; 4096];
    assert_eq!(
        c.symlink(&root, b"long", &long).map(|_| ()),
        Err(NAMETOOLONG)
    );
    assert_eq!(c.mknod_fifo(&root, b"fifo"), NOTSUPP);
    assert_eq!(c.lookup(&root, b"fifo").map(|_| ()), Err(NOENT));

    // LINK: one more name and link count; directories and taken names refused.
    let linked = c.link(&file, &dir.handle, b"alias").unwrap();
    assert_eq!((linked.fileid, linked.nlink), (made.attr.fileid, 2));
    assert_ne!(c.link(&dir.handle, &root, b"dirlink").map(|_| ()), Ok(()));
    assert_eq!(c.link(&file, &root, b"README.md").map(|_| ()), Err(EXIST));

    // RENAME: across directories, of a directory, replacing, into itself.
    c.rename(&root, b"new.txt", &dir.handle, b"moved").unwrap();
    assert_eq!(c.lookup(&root, b"new.txt").map(|_| ()), Err(NOENT));
    let (_, moved) = c.lookup(&dir.handle, b"moved").unwrap();
    assert_eq!(moved.fileid, made.attr.fileid);
    let sub = c.mkdir(&dir.handle, b"sub", 0o755).unwrap();
    c.rename(&dir.handle, b"sub", &root, b"top").unwrap();
    let (_, up) = c.lookup(&sub.handle, b"..").unwrap();
    assert_eq!(
        up.fileid,
        c.getattr(&root).unwrap().fileid,
        ".. follows a move"
    );
    assert_eq!(c.getattr(&dir.handle).unwrap().nlink, 1);
    assert_ne!(
        c.rename(&root, b"d", &dir.handle, b"inside").map(|_| ()),
        Ok(())
    );
    let (readme, readme_attr) = c.lookup(&root, b"README.md").unwrap();
    c.rename(&root, b"run.sh", &root, b"README.md").unwrap();
    assert_eq!(c.getattr(&readme), Err(STALE), "the replaced inode is gone");
    let (_, replaced) = c.lookup(&root, b"README.md").unwrap();
    assert_ne!(replaced.fileid, readme_attr.fileid);
    assert_eq!(replaced.mode, 0o755);
    let missing = c.rename(&root, b"absent", &root, b"x").map(|_| ());
    assert_eq!(missing, Err(NOENT));

    // REMOVE and RMDIR.
    c.remove(&dir.handle, b"alias").unwrap();
    assert_eq!(
        c.getattr(&file).unwrap().nlink,
        1,
        "the other name keeps it"
    );
    assert_eq!(c.remove(&root, b"absent").map(|_| ()), Err(NOENT));
    assert_eq!(c.remove(&root, b"d").map(|_| ()), Err(ISDIR));
    assert_eq!(c.rmdir(&root, b"d").map(|_| ()), Err(NOTEMPTY));
    assert_eq!(c.rmdir(&root, b"README.md").map(|_| ()), Err(NOTDIR));
    assert_eq!(c.rmdir(&root, b".").map(|_| ()), Err(INVAL));
    c.remove(&dir.handle, b"moved").unwrap();
    assert_eq!(c.getattr(&file), Err(STALE), "its last name is gone");
    c.rmdir(&root, b"d").unwrap();
    assert_eq!(c.getattr(&dir.handle), Err(STALE));

    // Names the export refuses or the protocol forbids.
    // An AppleDouble file is created detached (see the test below); other
    // kinds under such a name are refused.
    c.touch(&root, b"._new.txt", 0o644).unwrap();
    c.remove(&root, b"._new.txt").unwrap();
    assert_eq!(c.mkdir(&root, b"._d", 0o755).map(|_| ()), Err(ACCES));
    let refused = c.rename(&root, b"s", &root, b"._s").map(|_| ());
    assert_eq!(refused, Err(ACCES));
    assert_eq!(c.touch(&root, b".", 0o644).map(|_| ()), Err(EXIST));
    let long_name = vec![b'n'; 256];
    assert_eq!(
        c.touch(&root, &long_name, 0o644).map(|_| ()),
        Err(NAMETOOLONG)
    );

    // EXCLUSIVE: a retransmission finds its own file; another verifier does not.
    let first = c
        .create(&root, b"excl", How::Exclusive(*b"verifier"))
        .unwrap();
    let again = c
        .create(&root, b"excl", How::Exclusive(*b"verifier"))
        .unwrap();
    assert_eq!(first.attr.fileid, again.attr.fileid);
    let other = c.create(&root, b"excl", How::Exclusive(*b"another!"));
    assert_eq!(other.map(|_| ()), Err(EXIST));

    // ACCESS on a writable export grants changes by mode.
    let (guide, _) = c.walk_to(&root, "docs/guide.md").unwrap();
    assert_eq!(c.access(&guide, 0x3f), Ok(0x01 | 0x04 | 0x08));
    let (docs, _) = c.lookup(&root, b"docs").unwrap();
    assert_eq!(c.access(&docs, 0x3f), Ok(0x01 | 0x02 | 0x04 | 0x08 | 0x10));

    // Every serial handed out holds one reference: removed ones gave theirs back.
    let held = server.held();
    assert_eq!(
        (
            held.silly,
            held.retained,
            held.names_refused,
            held.companions,
            held.names_detached
        ),
        (0, 0, 2, 0, 1)
    );
    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn symlink_link_handles_preserve_opaque_targets_through_commit_and_fresh_view() {
    let base = temp("symlink-links");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    let (inherited, inherited_attr) = c.lookup(&root, b"link").unwrap();
    let inherited_alias = c.link(&inherited, &root, b"inherited-alias").unwrap();
    assert_eq!(
        (inherited_alias.fileid, inherited_alias.nlink),
        (inherited_attr.fileid, 2)
    );
    assert_eq!(c.readlink(&inherited).unwrap(), b"src/lib.rs");
    let target = b"../missing/\xff";
    let fresh = c.symlink(&root, b"opaque", target).unwrap();
    let separate = c.symlink(&root, b"distinct", target).unwrap();
    assert_ne!(separate.attr.fileid, fresh.attr.fileid);
    // NFS LINK takes a filehandle, so source-path symlink following is impossible.
    let linked = c.link(&fresh.handle, &root, b"opaque-alias").unwrap();
    assert_eq!(
        (linked.kind, linked.fileid, linked.nlink),
        (5, fresh.attr.fileid, 2)
    );
    let (alias, alias_attr) = c.lookup(&root, b"opaque-alias").unwrap();
    assert_eq!(alias_attr.fileid, fresh.attr.fileid);
    assert_eq!(c.readlink(&alias).unwrap(), target);
    assert_eq!(c.readlink(&fresh.handle).unwrap(), target);
    let (directory, _) = c.lookup(&root, b"docs").unwrap();
    assert_eq!(
        c.link(&directory, &root, b"directory-alias").map(|_| ()),
        Err(PERM)
    );
    assert!(rig.commit().history.is_some());
    let view = rig.view([78; 32]);
    let viewer = rig.serve_view(TcpListener::bind("127.0.0.1:0").unwrap(), &view, UID, GID);
    let mut v = Client::connect(viewer.local_addr(), UID, GID);
    let view_root = v.mnt("/");
    for (name, alias_name, expected) in [
        (
            b"link".as_slice(),
            b"inherited-alias".as_slice(),
            b"src/lib.rs".as_slice(),
        ),
        (
            b"opaque".as_slice(),
            b"opaque-alias".as_slice(),
            target.as_slice(),
        ),
    ] {
        let (a, a_attr) = v.lookup(&view_root, name).unwrap();
        let (b, b_attr) = v.lookup(&view_root, alias_name).unwrap();
        assert_eq!(
            (a_attr.kind, a_attr.fileid, a_attr.nlink),
            (5, b_attr.fileid, 2)
        );
        assert_eq!(b_attr.nlink, 2);
        assert_eq!(v.readlink(&a).unwrap(), expected);
        assert_eq!(v.readlink(&b).unwrap(), expected);
    }
    drop(v);
    assert_eq!(viewer.stop().retained, 0);
    rig.close_view(view);
    c.remove(&root, b"opaque").unwrap();
    assert_eq!(c.getattr(&alias).unwrap().nlink, 1);
    assert_eq!(c.readlink(&alias).unwrap(), target);
    c.remove(&root, b"opaque-alias").unwrap();
    assert_eq!(c.getattr(&alias), Err(STALE));
    assert!(rig.commit().history.is_some());
    let view = rig.view([79; 32]);
    let viewer = rig.serve_view(TcpListener::bind("127.0.0.1:0").unwrap(), &view, UID, GID);
    let mut v = Client::connect(viewer.local_addr(), UID, GID);
    let view_root = v.mnt("/");
    assert_eq!(v.lookup(&view_root, b"opaque").map(|_| ()), Err(NOENT));
    assert_eq!(
        v.lookup(&view_root, b"opaque-alias").map(|_| ()),
        Err(NOENT)
    );
    let (distinct, attr) = v.lookup(&view_root, b"distinct").unwrap();
    assert_eq!(attr.nlink, 1);
    assert_eq!(v.readlink(&distinct).unwrap(), target);
    drop(v);
    assert_eq!(viewer.stop().retained, 0);
    rig.close_view(view);
    drop(c);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn silly_renames_stay_out_of_the_workspace() {
    let base = temp("silly");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    for (silly, name) in [(LINUX_SILLY, &b"open.bin"[..]), (MAC_SILLY, b"open2.bin")] {
        let made = c.touch(&root, name, 0o644).unwrap();
        c.write(&made.handle, 0, b"still open").unwrap();
        assert_eq!(c.lookup(&root, silly).map(|_| ()), Err(NOENT));
        c.rename(&root, name, &root, silly).unwrap();
        assert_eq!(c.lookup(&root, name).map(|_| ()), Err(NOENT));
        let (handle, attr) = c.lookup(&root, silly).unwrap();
        assert_eq!(handle, made.handle);
        assert_eq!(attr.size, 10);
        // The open file stays readable, writable and truncatable.
        c.write(&handle, 10, b"!").unwrap();
        assert_eq!(c.read_all(&handle, 4096), b"still open!");
        let truncate = Set {
            size: Some(5),
            ..Set::default()
        };
        assert_eq!(
            c.setattr(&handle, truncate, None)
                .unwrap()
                .after
                .unwrap()
                .size,
            5
        );
        let (entries, _) = c.list(&root, 64 * 1024, true);
        assert!(entries.iter().all(|e| e.name != silly && e.name != name));
        assert_eq!(server.held().silly, 1);
        c.remove(&root, silly).unwrap();
        assert_eq!(c.getattr(&handle), Err(STALE));
        assert_eq!(server.held().silly, 0);
    }
    // A user's own names that only resemble the patterns are ordinary.
    let made = c.touch(&root, b".nfsrc", 0o644).unwrap();
    c.rename(&root, b".nfsrc", &root, b".nfs-old").unwrap();
    assert!(c.lookup(&root, b".nfs-old").is_ok());
    drop(made);
    // A silly name still held at Commit is not captured; neither is the
    // name it replaced.
    let kept = c.touch(&root, b"kept.bin", 0o644).unwrap();
    c.write(&kept.handle, 0, b"kept").unwrap();
    c.rename(&root, b"kept.bin", &root, LINUX_SILLY).unwrap();
    let done = rig.commit();
    assert!(done.history.is_some(), "{:?}", done.history);
    let view = rig.view([76; 32]);
    let viewer = rig.serve_view(TcpListener::bind("127.0.0.1:0").unwrap(), &view, UID, GID);
    let mut v = Client::connect(viewer.local_addr(), UID, GID);
    let view_root = v.mnt("/");
    let (entries, _) = v.list(&view_root, 64 * 1024, false);
    let names: Vec<Vec<u8>> = entries.into_iter().map(|e| e.name).collect();
    assert!(names.contains(&b".nfs-old".to_vec()));
    assert!(!names
        .iter()
        .any(|n| n.starts_with(b".nfs0") || n == b"kept.bin"));
    drop(v);
    let view_released = viewer.stop();
    assert_eq!(view_released.retained, 0);
    rig.close_view(view);
    // Release gives the silly inode back.
    drop(c);
    let released = server.stop();
    assert_eq!((released.silly, released.silly_renamed), (1, 3));
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn apple_double_files_stay_out_of_the_workspace() {
    let base = temp("appledouble");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    // What macOS copyfile does for a source carrying extended attributes:
    // the data file, then its `._` companion with the attributes.
    let data = c.touch(&root, b"copied.rs", 0o644).unwrap();
    c.write(&data.handle, 0, b"fn main() {}").unwrap();
    let made = c.touch(&root, b"._copied.rs", 0o644).unwrap();
    // The companion is the export's alone: the directory it names is answered
    // whole in both halves of wcc_data, so the client keeps its cached
    // attributes of the directory (see the job-count test for the facts).
    assert!(made.directory.before.is_some() && made.directory.after.is_some());
    c.write(&made.handle, 0, b"AppleDouble header").unwrap();
    // It reads back under its name for the export's life ...
    let (handle, attr) = c.lookup(&root, b"._copied.rs").unwrap();
    assert_eq!(handle, made.handle);
    assert_eq!(attr.size, 18);
    assert_eq!(c.read_all(&handle, 4096), b"AppleDouble header");
    // ... opening it again truncates it, GUARDED finds it taken ...
    let truncate = Set {
        size: Some(0),
        ..Set::default()
    };
    let again = c
        .create(&root, b"._copied.rs", How::Unchecked(truncate))
        .unwrap();
    assert_eq!(
        (again.handle.clone(), again.attr.size),
        (made.handle.clone(), 0)
    );
    let guarded = c.create(&root, b"._copied.rs", How::Guarded(Set::default()));
    assert_eq!(guarded.map(|_| ()), Err(EXIST));
    // ... READDIR does not list it, it moves only to another AppleDouble name,
    // and a real file cannot take such a name.
    let (entries, _) = c.list(&root, 64 * 1024, true);
    assert!(entries.iter().all(|e| !e.name.starts_with(b"._")));
    c.rename(&root, b"._copied.rs", &root, b"._moved.rs")
        .unwrap();
    assert_eq!(c.lookup(&root, b"._copied.rs").map(|_| ()), Err(NOENT));
    let back = c
        .rename(&root, b"._moved.rs", &root, b"plain.rs")
        .map(|_| ());
    assert_eq!(back, Err(ACCES));
    let onto = c.rename(&root, b"copied.rs", &root, b"._x").map(|_| ());
    assert_eq!(onto, Err(ACCES));
    assert_eq!(server.held().companions, 1);
    // REMOVE gives it back.
    c.remove(&root, b"._moved.rs").unwrap();
    assert_eq!(c.getattr(&handle), Err(STALE));
    assert_eq!(server.held().companions, 0);
    // One still held at Commit is not captured; the data file is.
    let kept = c.touch(&root, b"._kept", 0o644).unwrap();
    c.write(&kept.handle, 0, b"kept").unwrap();
    let done = rig.commit();
    assert!(done.history.is_some(), "{:?}", done.history);
    let view = rig.view([77; 32]);
    let viewer = rig.serve_view(TcpListener::bind("127.0.0.1:0").unwrap(), &view, UID, GID);
    let mut v = Client::connect(viewer.local_addr(), UID, GID);
    let view_root = v.mnt("/");
    let (entries, _) = v.list(&view_root, 64 * 1024, false);
    let names: Vec<Vec<u8>> = entries.into_iter().map(|e| e.name).collect();
    assert!(names.contains(&b"copied.rs".to_vec()));
    assert!(!names.iter().any(|n| n.starts_with(b"._")));
    drop(v);
    let view_released = viewer.stop();
    assert_eq!(view_released.retained, 0);
    rig.close_view(view);
    drop(c);
    let released = server.stop();
    assert_eq!(
        (
            released.silly,
            released.companions,
            released.names_detached,
            released.names_refused
        ),
        (0, 1, 2, 1)
    );
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn apple_double_link_refuses_a_workspace_held_dot_underscore_name() {
    let base = temp("appledouble-link-workspace-name");
    let tree = base.join("tree");
    source(&tree);
    // The Workspace view holds real `._` entries (file, directory, symlink and
    // a file in a subdirectory). Those names belong to the Workspace, not a
    // companion, and a companion must never shadow them.
    fs::write(tree.join("._held"), b"workspace keeps this\n").unwrap();
    fs::create_dir(tree.join("._hdir")).unwrap();
    fs::write(tree.join("._hdir/inside.txt"), b"inside held dir\n").unwrap();
    std::os::unix::fs::symlink("README.md", tree.join("._hlink")).unwrap();
    fs::write(tree.join("src/._held"), b"nested workspace keeps this\n").unwrap();
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    // The Workspace file is served as an ordinary file under its `._` name.
    let _ = c.lookup(&root, b"._held").unwrap();
    // A companion exists under another `._` name.
    let comp = c.touch(&root, b"._comp", 0o644).unwrap();
    c.write(&comp.handle, 0, b"AppleDouble header").unwrap();
    // LINK of that companion onto the Workspace-held `._held` is refused with
    // NFS3ERR_ACCES, so the companion never shadows the Workspace file.
    let linked = c.link(&comp.handle, &root, b"._held").map(|_| ());
    assert_eq!(linked, Err(ACCES));
    // The Workspace file is untouched: still reachable, with its own bytes.
    let (again, _) = c.lookup(&root, b"._held").unwrap();
    assert_eq!(c.read_all(&again, 4096), b"workspace keeps this\n");
    // Workspace-held `._` directory, symlink and subdirectory file are equally
    // protected from companion LINK and remain intact.
    assert_eq!(
        c.link(&comp.handle, &root, b"._hdir").map(|_| ()),
        Err(ACCES)
    );
    let (hdir, hdir_attr) = c.lookup(&root, b"._hdir").unwrap();
    assert_eq!(hdir_attr.kind, 2);
    let (inside, _) = c.lookup(&hdir, b"inside.txt").unwrap();
    assert_eq!(c.read_all(&inside, 4096), b"inside held dir\n");
    assert_eq!(
        c.link(&comp.handle, &root, b"._hlink").map(|_| ()),
        Err(ACCES)
    );
    let (hlink, hlink_attr) = c.lookup(&root, b"._hlink").unwrap();
    assert_eq!(hlink_attr.kind, 5);
    assert_eq!(c.readlink(&hlink).unwrap(), b"README.md");
    let (src, _) = c.lookup(&root, b"src").unwrap();
    assert_eq!(
        c.link(&comp.handle, &src, b"._held").map(|_| ()),
        Err(ACCES)
    );
    let (nested, _) = c.lookup(&src, b"._held").unwrap();
    assert_eq!(c.read_all(&nested, 4096), b"nested workspace keeps this\n");
    // A companion handle is a regular file, never a directory: using it as the
    // parent directory for LINK or CREATE answers NFS3ERR_NOTDIR, not STALE.
    assert_eq!(
        c.link(&comp.handle, &comp.handle, b"._held").map(|_| ()),
        Err(NOTDIR)
    );
    assert_eq!(
        c.touch(&comp.handle, b"._x", 0o644).map(|_| ()),
        Err(NOTDIR)
    );
    // Only the companion `._comp` is here; no second name was added.
    assert_eq!(server.held().companions, 1);
    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn apple_double_exclusive_create_honors_its_verifier() {
    let base = temp("appledouble-exclusive");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    // An EXCLUSIVE CREATE of a `._` companion and its retransmission.
    let first = c
        .create(&root, b"._xattr", How::Exclusive(*b"verifier"))
        .unwrap();
    c.write(&first.handle, 0, b"AppleDouble header").unwrap();
    let replay = c
        .create(&root, b"._xattr", How::Exclusive(*b"verifier"))
        .unwrap();
    assert_eq!(first.attr.fileid, replay.attr.fileid);
    assert_eq!(c.read_all(&replay.handle, 4096), b"AppleDouble header");
    // A different verifier, and GUARDED, find the companion name taken.
    let other = c.create(&root, b"._xattr", How::Exclusive(*b"another!"));
    assert_eq!(other.map(|_| ()), Err(EXIST));
    let guarded = c.create(&root, b"._xattr", How::Guarded(Set::default()));
    assert_eq!(guarded.map(|_| ()), Err(EXIST));
    // After REMOVE and recreation (GUARDED or a new EXCLUSIVE verifier), a
    // retransmission with the retired verifier answers EXIST, while the new
    // verifier matches the recreated companion.
    c.remove(&root, b"._xattr").unwrap();
    let recreated_guarded = c
        .create(&root, b"._xattr", How::Guarded(Set::default()))
        .unwrap();
    assert_ne!(recreated_guarded.attr.fileid, first.attr.fileid);
    assert_eq!(
        c.create(&root, b"._xattr", How::Exclusive(*b"verifier"))
            .map(|_| ()),
        Err(EXIST)
    );
    c.remove(&root, b"._xattr").unwrap();
    let second = c
        .create(&root, b"._xattr", How::Exclusive(*b"secondv2"))
        .unwrap();
    assert_ne!(second.attr.fileid, first.attr.fileid);
    assert_eq!(
        c.create(&root, b"._xattr", How::Exclusive(*b"verifier"))
            .map(|_| ()),
        Err(EXIST)
    );
    let second_replay = c
        .create(&root, b"._xattr", How::Exclusive(*b"secondv2"))
        .unwrap();
    assert_eq!(second.attr.fileid, second_replay.attr.fileid);
    assert_eq!(server.held().companions, 1);
    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn apple_double_companions_spill_preserve_all_bytes_reclaim_orphans_and_clean_up() {
    use layerfs_nfs::apple_double::companions::{FILE_BYTES, HELD};
    let base = temp("appledouble-spill");
    let tree = base.join("tree");
    source(&tree);
    let mut rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));

    // 1. Pre-populate a leftover file in the spill directory (simulating a
    //    crashed daemon) and configure a small resident budget (64 KiB) so
    //    spilling is exercised across both the old 4096 companion count and
    //    the memory budget.
    let spill_dir = base.join("spill-export");
    fs::create_dir_all(&spill_dir).unwrap();
    let stale_residue = spill_dir.join("stale-from-crash");
    fs::write(&stale_residue, b"leftover").unwrap();
    assert!(stale_residue.exists());

    let budget = 64 * 1024;
    rig.companion_spill_dir = Some(spill_dir.clone());
    rig.companion_resident_bytes = budget;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    assert!(
        !stale_residue.exists(),
        "starting an export cleans any leftover spill directory from an earlier crash"
    );
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");

    // 2. Removing a main file, silly-renaming it, or replacing it with RENAME
    //    drops its paired `._<name>` companion and deletes its spilled disk
    //    file at once. Plain non-replacing RENAME (`mv plain_a plain_b`)
    //    cleans only the destination side so the client can subsequently
    //    rename `._plain_a -> ._plain_b`.
    let big_payload = pattern(11, 40 * 1024);
    c.touch(&root, b"rm.txt", 0o644).unwrap();
    let rm_ad = c.touch(&root, b"._rm.txt", 0o644).unwrap();
    c.write(&rm_ad.handle, 0, &big_payload).unwrap();
    c.touch(&root, b"silly.txt", 0o644).unwrap();
    let silly_ad = c.touch(&root, b"._silly.txt", 0o644).unwrap();
    c.write(&silly_ad.handle, 0, &big_payload).unwrap();
    // Second 40 KiB write crosses the 64 KiB budget, spilling `._rm.txt`.
    let rm_spill_file = spill_dir.join(client::serial(&rm_ad.handle).to_string());
    assert!(
        rm_spill_file.is_file(),
        "oldest companion body spilled to disk"
    );
    assert!(server.held().companion_bytes <= budget);
    assert_eq!(spilled(&spill_dir), (1, big_payload.len() as u64));
    // The scratch directory and its files are this user's alone, whatever the
    // process umask is.
    for (path, mode) in [(&spill_dir, 0o700), (&rm_spill_file, 0o600)] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            mode,
            "{}",
            path.display()
        );
    }

    c.remove(&root, b"rm.txt").unwrap();
    assert!(
        !rm_spill_file.exists(),
        "removing the main file unlinks its spilled companion file"
    );
    assert_eq!(c.lookup(&root, b"._rm.txt").map(|_| ()), Err(NOENT));
    assert_eq!(c.getattr(&rm_ad.handle), Err(STALE));

    c.rename(&root, b"silly.txt", &root, MAC_SILLY).unwrap();
    assert_eq!(server.held().companions, 0);
    assert_eq!(c.getattr(&silly_ad.handle), Err(STALE));
    c.remove(&root, MAC_SILLY).unwrap();

    c.touch(&root, b"src.txt", 0o644).unwrap();
    c.touch(&root, b"dst.txt", 0o644).unwrap();
    let dst_ad = c.touch(&root, b"._dst.txt", 0o644).unwrap();
    c.write(&dst_ad.handle, 0, &big_payload).unwrap();
    let src_ad = c.touch(&root, b"._src.txt", 0o644).unwrap();
    c.write(&src_ad.handle, 0, &big_payload).unwrap();
    let dst_spill_file = spill_dir.join(client::serial(&dst_ad.handle).to_string());
    assert!(dst_spill_file.is_file());
    c.rename(&root, b"src.txt", &root, b"dst.txt").unwrap();
    assert!(
        !dst_spill_file.exists(),
        "replacing RENAME unlinks the destination's spilled companion"
    );
    assert_eq!(c.getattr(&dst_ad.handle), Err(STALE));
    // Source companion `._src.txt` is still present so the client can rename
    // it to `._dst.txt`, then remove `dst.txt`.
    c.rename(&root, b"._src.txt", &root, b"._dst.txt").unwrap();
    assert_eq!(c.read_all(&src_ad.handle, 64 * 1024), big_payload);
    c.remove(&root, b"dst.txt").unwrap();
    assert_eq!(server.held().companions, 0);
    assert_eq!(server.held().companion_bytes, 0);

    // 3. Create and write > 4096 companions (4160), crossing both the old
    //    4096 cap and the 64 KiB resident memory budget: every CREATE, WRITE
    //    and READ succeeds, resident bytes never exceed `budget`, spilled
    //    files exist on disk, and the earliest companions read back byte for
    //    byte (0 data loss).
    const TOTAL_COUNT: usize = 4160;
    let mut handles = Vec::with_capacity(TOTAL_COUNT);
    for i in 0..TOTAL_COUNT {
        let name = format!("._c-{i}");
        let made = c.touch(&root, name.as_bytes(), 0o644).unwrap();
        let payload = if i < 32 || i % 128 == 0 {
            format!("companion-payload-{i:04}-{}", "x".repeat(2048)).into_bytes()
        } else {
            format!("short-{i:04}").into_bytes()
        };
        c.write(&made.handle, 0, &payload).unwrap();
        assert!(
            server.held().companion_bytes <= budget,
            "resident bytes {} exceeded budget {budget} at {i}",
            server.held().companion_bytes
        );
        let serial = client::serial(&made.handle);
        handles.push((made.handle, serial, payload));
    }
    assert_eq!(server.held().companions, TOTAL_COUNT);
    assert_eq!(server.held().names_refused, 0);
    assert!(
        spilled(&spill_dir).0 > 0,
        "companions beyond the resident budget are on disk"
    );
    assert!(spill_dir.join(handles[0].1.to_string()).is_file());

    // Earliest, middle and latest companions all read back byte-for-byte.
    for idx in [
        0,
        1,
        2,
        15,
        31,
        128,
        1024,
        2048,
        4095,
        4096,
        TOTAL_COUNT - 1,
    ] {
        let (ref handle, _, ref expected) = handles[idx];
        let name = format!("._c-{idx}");
        let (looked, attr) = c.lookup(&root, name.as_bytes()).unwrap();
        assert_eq!(&looked, handle);
        assert_eq!(attr.size, expected.len() as u64);
        assert_eq!(
            c.read_all(handle, 64 * 1024),
            *expected,
            "companion {idx} content mismatch"
        );
    }

    // Overwriting and truncating an already-spilled companion works via
    // pread/pwrite/set_len and removes its disk file on explicit REMOVE.
    let (ref h0, id0, _) = handles[0];
    c.write(h0, 0, b"updated-header").unwrap();
    let shrink = Set {
        size: Some(14),
        ..Set::default()
    };
    c.setattr(h0, shrink, None).unwrap();
    assert_eq!(c.read_all(h0, 64), b"updated-header");
    c.remove(&root, b"._c-0").unwrap();
    assert!(!spill_dir.join(id0.to_string()).exists());

    // Single-file limit `FILE_BYTES` (1 MiB) is still enforced (`NFS3ERR_FBIG`).
    const FBIG: u32 = 27;
    let (ref h_last, _, _) = handles[TOTAL_COUNT - 1];
    assert_eq!(c.write(h_last, FILE_BYTES, b"!").map(|_| ()), Err(FBIG));

    // 4. Stopping the export removes the entire spill directory.
    drop(c);
    let released = server.stop();
    assert_eq!(released.companions, TOTAL_COUNT - 1);
    assert!(released.companion_bytes <= budget);
    assert!(
        !spill_dir.exists(),
        "export stop removes the spill directory"
    );

    // 5. At the index bound (`companions_held`; default `HELD` = 65_536):
    //    orphan companions (whose paired main file is not in `Table::by_name`)
    //    are reclaimed first so new creations succeed; when all slots are
    //    held by live main files, `CREATE` answers `NFS3ERR_NOSPC`.
    assert_eq!(HELD, 65_536);
    let small_cap = 8;
    let cap_spill = base.join("spill-cap");
    rig.companion_spill_dir = Some(cap_spill.clone());
    rig.companions_held = small_cap;
    rig.companion_resident_bytes = 1024;
    let server2 = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c2 = Client::connect(server2.local_addr(), UID, GID);
    let root2 = c2.mnt("/");

    // Create 4 live pairs (main file + companion) and 4 orphan companions
    // (no main file created), filling all 8 index slots and spilling some.
    for i in 0..4 {
        let main = format!("live-{i}");
        let comp = format!("._live-{i}");
        c2.touch(&root2, main.as_bytes(), 0o644).unwrap();
        let ad = c2.touch(&root2, comp.as_bytes(), 0o644).unwrap();
        c2.write(&ad.handle, 0, &[b'L'; 512]).unwrap();
    }
    let mut orphan_handles = Vec::new();
    for i in 0..4 {
        let comp = format!("._orphan-{i}");
        let ad = c2.touch(&root2, comp.as_bytes(), 0o644).unwrap();
        c2.write(&ad.handle, 0, &[b'O'; 512]).unwrap();
        let serial = client::serial(&ad.handle);
        orphan_handles.push((ad.handle, serial));
    }
    assert_eq!(server2.held().companions, small_cap);

    // Creating 4 more live pairs at the bound reclaims the 4 orphans (and
    // unlinks their spilled files) while preserving the first 4 live pairs.
    for i in 4..small_cap {
        let main = format!("live-{i}");
        let comp = format!("._live-{i}");
        c2.touch(&root2, main.as_bytes(), 0o644).unwrap();
        let ad = c2.touch(&root2, comp.as_bytes(), 0o644).unwrap();
        c2.write(&ad.handle, 0, &[b'N'; 128]).unwrap();
    }
    assert_eq!(server2.held().companions, small_cap);
    assert_eq!(server2.held().names_refused, 0);
    for (oh, oid) in &orphan_handles {
        assert_eq!(c2.getattr(oh), Err(STALE));
        assert!(!cap_spill.join(oid.to_string()).exists());
    }
    for i in 0..4 {
        let comp = format!("._live-{i}");
        let (lh, _) = c2.lookup(&root2, comp.as_bytes()).unwrap();
        assert_eq!(c2.read_all(&lh, 1024), vec![b'L'; 512]);
    }

    // Now all 8 slots belong to live main files: one more companion CREATE
    // finds no orphans to reclaim and answers `NFS3ERR_NOSPC`. Repeated
    // refusals count individually but log at most once per minute per export.
    c2.touch(&root2, b"extra", 0o644).unwrap();
    for _ in 0..3 {
        assert_eq!(c2.touch(&root2, b"._extra", 0o644).map(|_| ()), Err(NOSPC));
    }
    assert_eq!(server2.held().names_refused, 3);
    // Existing names still honor GUARDED / UNCHECKED when the table is full.
    assert_eq!(
        c2.create(&root2, b"._live-0", How::Guarded(Set::default()))
            .map(|_| ()),
        Err(EXIST)
    );
    c2.touch(&root2, b"._live-0", 0o644).unwrap();
    c2.remove(&root2, b"live-7").unwrap();
    c2.touch(&root2, b"._extra", 0o644).unwrap();
    assert_eq!(server2.held().names_refused, 3);

    drop(c2);
    let released2 = server2.stop();
    assert!(!cap_spill.exists());
    let (_, outstanding) = rig.stop(released2);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn two_guarded_creates_of_one_companion_name_leave_one_entry() {
    let base = temp("appledouble-create-race");
    let tree = base.join("tree");
    source(&tree);
    let mut rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    rig.companions_held = 8;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let mut other = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    c.touch(&root, b"dup", 0o644).unwrap();

    // Two actual connections start each CREATE together. Repeat the schedule
    // with an empty companion table, so every round exercises first insertion.
    std::thread::scope(|scope| {
        // Rendezvous for each pair of requests without starting two new
        // threads per round. The peer waits for the next round until the
        // first client has removed the companion and checked its handle.
        let (start, rounds) = std::sync::mpsc::sync_channel(0);
        let (send, replies) = std::sync::mpsc::channel();
        let peer = &mut other;
        let parent = &root;
        scope.spawn(move || {
            for () in rounds {
                let result = peer.create(parent, b"._dup", How::Guarded(Set::default()));
                send.send(result).unwrap();
            }
        });
        for _ in 0..4096 {
            start.send(()).unwrap();
            let a = c.create(&root, b"._dup", How::Guarded(Set::default()));
            let b = replies.recv().unwrap();
            let mut statuses = [
                a.as_ref().map(|_| OK).unwrap_or_else(|e| *e),
                b.as_ref().map(|_| OK).unwrap_or_else(|e| *e),
            ];
            statuses.sort();
            assert_eq!(statuses, [OK, EXIST]);
            let made = a.or(b).unwrap();
            assert_eq!(server.held().companions, 1);
            c.remove(&root, b"._dup").unwrap();
            assert_eq!(server.held().companions, 0);
            assert_eq!(c.getattr(&made.handle), Err(STALE));
        }
    });
    c.touch(&root, b"._dup", 0o644).unwrap();
    assert_eq!(server.held().names_refused, 0);
    drop((c, other));
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_guarded_create_reclaims_the_last_slot_for_one_entry_only() {
    let base = temp("appledouble-create-race-bound");
    let tree = base.join("tree");
    source(&tree);
    let mut rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    rig.companions_held = 3;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let mut other = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    c.touch(&root, b"dup", 0o644).unwrap();
    // Two slots belong to live main files, which reclamation must keep.
    for index in 0..2 {
        let main = format!("live-{index}");
        let companion = format!("._live-{index}");
        c.touch(&root, main.as_bytes(), 0o644).unwrap();
        let made = c.touch(&root, companion.as_bytes(), 0o644).unwrap();
        c.write(&made.handle, 0, &[b'L'; 64]).unwrap();
    }
    assert_eq!(server.held().companions_slotted, 2);
    // Every round fills the last slot with a companion whose main file does not
    // exist, so both creates below are over the bound and one of them has to
    // reclaim that orphan while it holds no companion lock.
    for round in 0..256 {
        let orphan = format!("._orphan-{round}");
        let made = c.touch(&root, orphan.as_bytes(), 0o644).unwrap();
        c.write(&made.handle, 0, &[b'O'; 64]).unwrap();
        assert_eq!(server.held().companions_slotted, 3, "round {round}");
        let start = std::sync::Barrier::new(2);
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                start.wait();
                c.create(&root, b"._dup", How::Guarded(Set::default()))
            });
            let b = scope.spawn(|| {
                start.wait();
                other.create(&root, b"._dup", How::Guarded(Set::default()))
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        let mut statuses = [
            a.as_ref().map(|_| OK).unwrap_or_else(|status| *status),
            b.as_ref().map(|_| OK).unwrap_or_else(|status| *status),
        ];
        statuses.sort();
        assert_eq!(statuses, [OK, EXIST], "round {round}");
        // The two live pairs and the one name: the loser inserted no second
        // serial for a name that is already taken.
        assert_eq!(server.held().companions_slotted, 3, "round {round}");
        assert_eq!(server.held().companions, 3, "round {round}");
        assert_eq!(c.getattr(&made.handle), Err(STALE), "round {round}");
        c.remove(&root, b"._dup").unwrap();
        assert_eq!(server.held().companions_slotted, 2, "round {round}");
    }
    assert_eq!(server.held().names_refused, 0);
    drop((c, other));
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_renamed_hard_link_alias_keeps_the_inodes_recalled_name_bound() {
    let base = temp("appledouble-rename-alias");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    // Two exports of one mount: the second one moves a name the first one does
    // not observe, as another client of the same Workspace would.
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let second = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let mut them = Client::connect(second.local_addr(), UID, GID);
    let root = c.mnt("/");
    let their_root = them.mnt("/");

    // One inode, three names: the export recalls it by `p` and holds `q` as an
    // alias of it.
    let main = c.touch(&root, b"p", 0o644).unwrap();
    c.link(&main.handle, &root, b"q").unwrap();
    assert_eq!(c.lookup(&root, b"p").unwrap().0, main.handle);
    // RENAME of `q` to `r` keeps `p` as the recalled name; the next RENAME moves
    // `p` itself, which is an alias, so `r` stops being the recalled name and
    // is still one of the inode's names.
    c.rename(&root, b"q", &root, b"r").unwrap();
    c.rename(&root, b"p", &root, b"s").unwrap();

    // The other export moves and then removes `r`; this export removes `s`,
    // which is the inode's last name: it retires the inode, and `r` must leave
    // the name index with it.
    them.rename(&their_root, b"r", &their_root, b"t").unwrap();
    them.remove(&their_root, b"t").unwrap();
    c.remove(&root, b"s").unwrap();

    // A `._r` companion created while `r` is gone belongs to no inode.
    c.touch(&root, b"._r", 0o644).unwrap();
    let companion = c.lookup(&root, b"._r").unwrap().0;
    let payload = b"a companion of no inode";
    c.write(&companion, 0, payload).unwrap();

    // A new file takes the name `r`; the companion is still reachable by name.
    them.touch(&their_root, b"r", 0o644).unwrap();
    let (fresh, _) = c.lookup(&root, b"r").unwrap();
    assert_ne!(fresh, main.handle);
    let (found, _) = c
        .lookup(&root, b"._r")
        .expect("the companion still belongs to no inode");
    assert_eq!(found, companion);
    assert_eq!(c.read_all(&found, 64), payload);

    drop((c, them));
    let released = server.stop();
    second.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_companion_survives_reclaim_after_its_main_file_gains_a_second_name() {
    let base = temp("appledouble-hardlink-reclaim");
    let tree = base.join("tree");
    source(&tree);
    let mut rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    rig.companions_held = 2;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    let main = c.touch(&root, b"anchor", 0o644).unwrap();
    let companion = c.touch(&root, b"._anchor", 0o644).unwrap();
    let payload = b"held-cap-preserve-me";
    c.write(&companion.handle, 0, payload).unwrap();
    c.link(&main.handle, &root, b"anchor-alias").unwrap();
    let orphan = c.touch(&root, b"._orphan", 0o644).unwrap();
    assert_eq!(server.held().companions, 2);
    c.touch(&root, b"other", 0o644).unwrap();
    c.touch(&root, b"._other", 0o644).unwrap();
    assert_eq!(c.read_all(&companion.handle, 1024), payload);
    assert_eq!(c.lookup(&root, b"anchor").unwrap().0, main.handle);
    assert_eq!(c.lookup(&root, b"anchor-alias").unwrap().0, main.handle);
    assert_eq!(c.getattr(&orphan.handle), Err(STALE));
    assert_eq!(server.held().companions, 2);
    assert_eq!(server.held().names_refused, 0);
    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

/// The process's soft and hard `RLIMIT_NOFILE`.
fn nofile_limits() -> (libc::rlim_t, libc::rlim_t) {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` only fills the limit structure it is given.
    let asked = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
    assert_eq!(asked, 0, "RLIMIT_NOFILE is readable");
    (limit.rlim_cur, limit.rlim_max)
}

/// Sets the process's soft `RLIMIT_NOFILE`, leaving the hard limit alone.
fn set_nofile_soft(soft: libc::rlim_t) {
    let (_, hard) = nofile_limits();
    let limit = libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    };
    // SAFETY: a soft limit at or below the hard limit is always allowed.
    let set = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    assert_eq!(set, 0, "soft RLIMIT_NOFILE is settable");
}

/// Puts the process's soft `RLIMIT_NOFILE` back when it drops, `panic` included.
struct SoftNofile(libc::rlim_t);
impl SoftNofile {
    fn lower(soft: libc::rlim_t) -> Self {
        let (was, _) = nofile_limits();
        set_nofile_soft(soft);
        Self(was)
    }
}
impl Drop for SoftNofile {
    fn drop(&mut self) {
        set_nofile_soft(self.0);
    }
}

/// The descriptors this process holds, counted from the kernel's own view.
fn open_fds() -> Option<usize> {
    ["/dev/fd", "/proc/self/fd"]
        .into_iter()
        .find_map(|dir| fs::read_dir(dir).ok())
        .map(|entries| entries.flatten().count())
}

/// The processor time this process has used.
fn cpu_time() -> Duration {
    // SAFETY: an all-zero `rusage` is valid, and `getrusage` only fills it.
    let (asked, usage) = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        (libc::getrusage(libc::RUSAGE_SELF, &mut usage), usage)
    };
    assert_eq!(asked, 0, "the process's own usage is readable");
    let time = |at: libc::timeval| Duration::new(at.tv_sec as u64, at.tv_usec as u32 * 1000);
    time(usage.ru_utime) + time(usage.ru_stime)
}

#[test]
fn a_spilled_companion_keeps_its_length_and_bytes_together() {
    let base = temp("appledouble-spilled-race");
    let tree = base.join("tree");
    source(&tree);
    let mut rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    rig.companion_spill_dir = Some(base.join("spill-race"));
    // Smaller than the body below, which therefore lives on disk.
    rig.companion_resident_bytes = 1024;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let mut other = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");
    let name = b"._raced".as_slice();
    let made = c.touch(&root, b"raced", 0o644).unwrap();
    let ad = c.touch(&root, name, 0o644).unwrap();
    let payload = pattern(29, 2048);
    c.write(&ad.handle, 0, &payload).unwrap();
    assert_eq!(made.handle, c.lookup(&root, b"raced").unwrap().0);
    assert_eq!(server.held().companion_bytes, 0, "the body spilled");

    // A truncate and a write of this companion start together, round after
    // round: each runs to completion under the companion's own gate, so the
    // length a reply reports is always the length its file holds, and a read
    // never asks for bytes the file does not have (NFS3ERR_IO).
    for round in 0..64 {
        let start = std::sync::Barrier::new(2);
        let empty = Set {
            size: Some(0),
            ..Set::default()
        };
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                start.wait();
                c.setattr(&ad.handle, empty, None)
            });
            let b = scope.spawn(|| {
                start.wait();
                other.write(&ad.handle, 0, &payload)
            });
            (a.join().unwrap(), b.join().unwrap())
        });
        a.unwrap();
        b.unwrap();
        let size = c.getattr(&ad.handle).unwrap().size as usize;
        assert!(
            size == 0 || size == payload.len(),
            "round {round}: length {size} of a truncate or a write"
        );
        assert_eq!(
            c.read_all(&ad.handle, 4096).len(),
            size,
            "round {round}: the bytes served match the length"
        );
    }

    drop((c, other));
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

/// Set in the child process [`run_alone`] starts, so it runs the body of the one
/// test it was started for.
const FD_LIMIT_CHILD: &str = "LAYERFS_NFS_FD_LIMIT_CHILD";

/// Re-runs one test of this binary in its own process, so a change of
/// process-wide state (a soft `RLIMIT_NOFILE`, the descriptors this process
/// holds) can neither reach nor be reached by the tests running in parallel in
/// this one. `name` is selected with `--exact`, so exactly that test runs.
fn run_alone(marker: &str, name: &str) {
    // Bounded: a child that hangs is killed and fails this test, so it never
    // outlives the parent holding its server and spill directory.
    const DEADLINE: Duration = Duration::from_secs(90);
    let exe = std::env::current_exe().expect("the test binary's own path");
    let mut child = std::process::Command::new(exe)
        .arg("--exact")
        .arg(name)
        .arg("--test-threads=1")
        .env(marker, "1")
        .spawn()
        .expect("the test binary starts again");
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("the child's status") {
            break status;
        }
        if started.elapsed() >= DEADLINE {
            drop(child.kill());
            drop(child.wait());
            panic!("{name} did not finish within {DEADLINE:?} in its own process");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{name} failed in its own process");
}

/// An export whose process has no descriptor left waits between its accepts
/// instead of spinning, serves new clients once there are some again, and
/// stops promptly while there are none: the connection that wakes its accept
/// has a descriptor kept for it.
#[test]
fn an_export_out_of_descriptors_serves_again_and_still_stops() {
    if std::env::var_os(FD_LIMIT_CHILD).is_none() {
        run_alone(
            FD_LIMIT_CHILD,
            "an_export_out_of_descriptors_serves_again_and_still_stops",
        );
        return;
    }
    let base = temp("no-descriptors");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let address = server.local_addr();
    let mut c = Client::connect(address, UID, GID);
    let root = c.mnt("/");

    // Files on the low descriptor numbers, then one more client: the accept
    // that waits after it (Linux takes its descriptor before it waits) holds a
    // number above theirs.
    let mut low: Vec<_> = (0..100)
        .map(|_| fs::File::open("/dev/null").unwrap())
        .collect();
    let mut other = Client::connect(address, UID, GID);
    assert_eq!(other.mnt("/"), root);
    std::thread::sleep(Duration::from_millis(50));
    // Only the number of the last file can be given out now, and the next
    // client takes it. On Linux each accept after that client's fails at once
    // until the limit is back; macOS drops the client and waits.
    let last = low.pop().unwrap();
    let limited = SoftNofile::lower(last.as_raw_fd() as libc::rlim_t + 1);
    drop(last);
    let late = std::net::TcpStream::connect(address);
    let before = cpu_time();
    std::thread::sleep(Duration::from_millis(200));
    let used = cpu_time() - before;
    drop(limited);
    drop((low, late));
    assert!(used < Duration::from_millis(100), "it spins: {used:?}");
    let mut again = Client::connect(address, UID, GID);
    assert_eq!(again.mnt("/"), root);

    let (soft, hard) = nofile_limits();
    let limited = SoftNofile::lower(soft.min(hard).min(256));
    let taken: Vec<_> = std::iter::from_fn(|| fs::File::open("/dev/null").ok()).collect();
    let started = std::time::Instant::now();
    let released = server.stop();
    let spent = started.elapsed();
    drop(taken);
    drop(limited);
    assert!(spent < Duration::from_secs(10), "{spent:?}");
    drop((c, other, again));
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

/// The export opens a spilled body by path for one operation and closes it
/// again, so companions far outnumbering the process's own file limit all
/// read and write: a descriptor per spilled body would end in `EMFILE` here.
#[test]
fn spilled_companions_outnumber_the_open_file_limit() {
    // The soft limit is process-wide and the descriptor count is the whole
    // process's: both are set and asserted in a process running this test
    // alone, never next to the tests this binary runs in parallel.
    if std::env::var_os(FD_LIMIT_CHILD).is_none() {
        run_alone(
            FD_LIMIT_CHILD,
            "spilled_companions_outnumber_the_open_file_limit",
        );
        return;
    }
    let base = temp("appledouble-fd");
    let tree = base.join("tree");
    source(&tree);
    let mut rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let spill_dir = base.join("spill-fd");
    rig.companion_spill_dir = Some(spill_dir.clone());
    rig.companion_resident_bytes = 1024;
    let budget = 1024;
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");

    // Four times as many companions as the process may hold open at once.
    // This process runs no other test: the limit and the count are its own.
    let (soft, hard) = nofile_limits();
    let limit = soft.min(hard).min(512);
    let count = limit as usize * 4;
    let payload = pattern(29, 600);
    let mut handles = Vec::with_capacity(count);
    {
        let _restored = SoftNofile::lower(limit);
        assert_eq!(nofile_limits().0, limit);
        for i in 0..count {
            let name = format!("._fd-{i}");
            let made = c.touch(&root, name.as_bytes(), 0o644).unwrap();
            c.write(&made.handle, 0, &payload).unwrap();
            let serial = client::serial(&made.handle);
            handles.push((made.handle, serial));
        }
        assert!(server.held().companion_bytes <= budget);
        let (on_disk, _) = spilled(&spill_dir);
        assert_eq!(on_disk, count - 1, "all but the newest body spilled");
        if let Some(fds) = open_fds() {
            assert!(
                fds < count / 4,
                "{fds} descriptors open for {count} companions"
            );
        }
        for (i, (handle, serial)) in handles.iter().enumerate() {
            assert_eq!(c.read_all(handle, 64 * 1024), payload, "companion {i}");
            // The newest body is still resident; every older one is on disk.
            assert_eq!(
                spill_dir.join(serial.to_string()).is_file(),
                i + 1 < count,
                "companion {i}"
            );
        }
        // The disk half still writes and truncates through its own open.
        let (ref h0, _) = handles[0];
        c.write(h0, 0, b"opened by path").unwrap();
        let shrink = Set {
            size: Some(14),
            ..Set::default()
        };
        c.setattr(h0, shrink, None).unwrap();
        assert_eq!(c.read_all(h0, 64), b"opened by path");
    }
    assert_eq!(nofile_limits().0, soft, "the soft limit is put back");

    drop(c);
    let released = server.stop();
    assert_eq!(released.companions, count);
    assert!(released.companion_bytes <= budget);
    assert!(
        !spill_dir.exists(),
        "export stop removes the spill directory"
    );
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_release_panic_keeps_the_current_and_later_tickets() {
    let base = temp("panic-release");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let watch = Arc::new(spy::Watch::default());
    let services = Arc::new(spy::Spy {
        inner: Arc::new(Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let bound = rig.bound.clone();
    let mut config = layerfs_nfs::ExportConfig::writable("/".into(), UID, GID);
    config.on_fence = Some(Arc::new(move || bound.revoke_publication()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = layerfs_nfs::Server::start(listener, services, rig.mount, config).unwrap();
    let mut c = Client::connect(server.local_addr(), UID, GID);
    c.wire = Some(watch.wire.clone());
    let root = c.mnt("/");
    let (file, _) = c.lookup(&root, b"README.md").unwrap();

    // One successful reply, two publications. The first release panics
    // before the owner can run it. The next call must see the fence.
    watch.panic_release.store(true, Ordering::Release);
    let bytes = pattern(1, layerfs_overlay::WRITE_WINDOW + 1);
    c.write(&file, 0, &bytes).unwrap();
    assert_eq!(c.getattr(&file).map(|_| ()), Err(5));
    let cause = server.fenced().expect("release fenced the export");
    assert!(cause.contains("injected ticket release panic"), "{cause}");
    assert_eq!(watch.published.load(Ordering::Acquire), 2);
    assert_eq!(watch.released_after.load(Ordering::Acquire), 1);
    assert_eq!(watch.owed.lock().unwrap().len(), 1);
    assert_eq!(server.held().retained, 2);
    assert!(rig.bound.commit_captured(&Default::default()).is_err());

    drop(c);
    let released = server.stop();
    assert_eq!(released.retained, 2);
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn tickets_are_released_only_after_the_reply() {
    let base = temp("tickets");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let watch = Arc::new(spy::Watch::default());
    let services = Arc::new(spy::Spy {
        inner: Arc::new(Mounted(rig.bound.clone())),
        watch: watch.clone(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = rig.export_services(listener, services, UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    c.wire = Some(watch.wire.clone());
    let root = c.mnt("/");

    let made = c.touch(&root, b"f", 0o644).unwrap();
    // 300 000 bytes are whole engine windows: one publication and one ticket
    // per window, all released after the one reply. The count follows the
    // engine's window, which #77 widened to the export's transfer size.
    let windows = 300_000_usize.div_ceil(layerfs_overlay::WRITE_WINDOW) as u64;
    c.write(&made.handle, 0, &pattern(2, 300_000)).unwrap();
    let truncate = Set {
        size: Some(10),
        ..Set::default()
    };
    c.setattr(&made.handle, truncate, None).unwrap();
    c.mkdir(&root, b"dir", 0o755).unwrap();
    c.rename(&root, b"f", &root, b"g").unwrap();
    c.remove(&root, b"g").unwrap();
    let published = watch.published.load(Ordering::Acquire);
    assert_eq!(published, 1 + windows + 1 + 1 + 1 + 1);
    // The last call's tickets are released just after its reply arrived.
    let settled = std::time::Instant::now() + Duration::from_secs(5);
    while watch.released_after.load(Ordering::Acquire) < published
        && std::time::Instant::now() < settled
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(watch.released_after.load(Ordering::Acquire), published);
    assert_eq!(
        watch.released_before.load(Ordering::Acquire),
        0,
        "{:?}",
        watch.log.lock().unwrap()
    );

    // A contended allocator: nothing is reserved and nothing created; the
    // client is told to retry later, and the retry succeeds.
    watch.refuse_serials.store(1, Ordering::Release);
    assert_eq!(c.touch(&root, b"later", 0o644).map(|_| ()), Err(JUKEBOX));
    assert_eq!(watch.refused.load(Ordering::Acquire), 1);
    assert_eq!(c.lookup(&root, b"later").map(|_| ()), Err(NOENT));
    assert_eq!(watch.published.load(Ordering::Acquire), published);
    assert!(c.touch(&root, b"later", 0o644).is_ok());

    // No ticket is left pending: the Workspace captures and commits.
    let done = rig.commit();
    assert!(done.history.is_some(), "{:?}", done.history);
    assert_eq!(server.held().retained, 0);
    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

/// The same operations, over NFS and on a host directory.
struct Twin<'a> {
    client: &'a mut Client,
    root: Vec<u8>,
    host: PathBuf,
}
impl Twin<'_> {
    fn handle(&mut self, path: &str) -> Vec<u8> {
        self.client.walk_to(&self.root, path).unwrap().0
    }
    fn split(path: &str) -> (&str, &str) {
        path.rsplit_once('/').unwrap_or(("", path))
    }
    fn mkdir(&mut self, path: &str, mode: u32) {
        let (parent, name) = Self::split(path);
        let parent = self.handle(parent);
        self.client.mkdir(&parent, name.as_bytes(), mode).unwrap();
        fs::create_dir(self.host.join(path)).unwrap();
        fs::set_permissions(self.host.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    fn write(&mut self, path: &str, offset: u64, data: &[u8]) {
        let (parent, name) = Self::split(path);
        let parent = self.handle(parent);
        let handle = match self.client.lookup(&parent, name.as_bytes()) {
            Ok((handle, _)) => handle,
            Err(_) => {
                let made = self.client.touch(&parent, name.as_bytes(), 0o644).unwrap();
                fs::write(self.host.join(path), b"").unwrap();
                fs::set_permissions(self.host.join(path), fs::Permissions::from_mode(0o644))
                    .unwrap();
                made.handle
            }
        };
        self.client.write_all(&handle, offset, data, 64 * 1024);
        use std::os::unix::fs::FileExt;
        let file = fs::OpenOptions::new()
            .write(true)
            .open(self.host.join(path))
            .unwrap();
        file.write_all_at(data, offset).unwrap();
    }
    fn truncate(&mut self, path: &str, size: u64) {
        let handle = self.handle(path);
        let set = Set {
            size: Some(size),
            ..Set::default()
        };
        self.client.setattr(&handle, set, None).unwrap();
        let file = fs::OpenOptions::new()
            .write(true)
            .open(self.host.join(path))
            .unwrap();
        file.set_len(size).unwrap();
    }
    fn chmod(&mut self, path: &str, mode: u32) {
        let handle = self.handle(path);
        let set = Set {
            mode: Some(mode),
            ..Set::default()
        };
        self.client.setattr(&handle, set, None).unwrap();
        fs::set_permissions(self.host.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    fn rename(&mut self, from: &str, to: &str) {
        let (a, an) = Self::split(from);
        let (b, bn) = Self::split(to);
        let (a, b) = (self.handle(a), self.handle(b));
        self.client
            .rename(&a, an.as_bytes(), &b, bn.as_bytes())
            .unwrap();
        fs::rename(self.host.join(from), self.host.join(to)).unwrap();
    }
    fn link(&mut self, existing: &str, new: &str) {
        let file = self.handle(existing);
        let (parent, name) = Self::split(new);
        let parent = self.handle(parent);
        self.client.link(&file, &parent, name.as_bytes()).unwrap();
        fs::hard_link(self.host.join(existing), self.host.join(new)).unwrap();
    }
    fn symlink(&mut self, path: &str, target: &str) {
        let (parent, name) = Self::split(path);
        let parent = self.handle(parent);
        self.client
            .symlink(&parent, name.as_bytes(), target.as_bytes())
            .unwrap();
        std::os::unix::fs::symlink(target, self.host.join(path)).unwrap();
    }
    fn remove(&mut self, path: &str) {
        let (parent, name) = Self::split(path);
        let parent = self.handle(parent);
        let directory = fs::symlink_metadata(self.host.join(path)).unwrap().is_dir();
        self.client
            .unlink(&parent, name.as_bytes(), directory)
            .unwrap();
        if directory {
            fs::remove_dir(self.host.join(path)).unwrap();
        } else {
            fs::remove_file(self.host.join(path)).unwrap();
        }
    }
    /// A file the client still has open when it is unlinked: renamed to a
    /// silly name over NFS, simply gone on the host.
    fn unlink_open(&mut self, path: &str) {
        let (parent, name) = Self::split(path);
        let parent = self.handle(parent);
        self.client
            .rename(&parent, name.as_bytes(), &parent, LINUX_SILLY)
            .unwrap();
        fs::remove_file(self.host.join(path)).unwrap();
    }
}

#[test]
fn a_commit_holds_what_the_same_operations_make_of_a_host_tree() {
    let base = temp("commit");
    let tree = base.join("tree");
    source(&tree);
    let host = base.join("host");
    fs::create_dir_all(&host).unwrap();
    assert!(std::process::Command::new("cp")
        .arg("-a")
        .arg(format!("{}/.", tree.display()))
        .arg(&host)
        .status()
        .unwrap()
        .success());
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    let mut t = Twin {
        client: &mut client,
        root,
        host: host.clone(),
    };
    t.mkdir("a", 0o755);
    t.mkdir("a/b", 0o700);
    t.mkdir("a/b/c", 0o755);
    t.write("a/b/c/big.bin", 0, &pattern(3, 400_000));
    t.write("a/b/c/big.bin", 123_456, &pattern(4, 70_000));
    t.truncate("a/b/c/big.bin", 350_001);
    t.write("a/empty", 0, b"");
    t.write("a/hello.txt", 0, b"hello\n");
    t.chmod("a/hello.txt", 0o755);
    t.write("README.md", 0, b"# rewritten\n");
    t.truncate("src/nested/deep.txt", 0);
    t.rename("a/hello.txt", "a/b/hello.txt");
    t.rename("a/b/c", "c-moved");
    t.link("a/b/hello.txt", "hello-alias");
    t.symlink("a/to-hello", "b/hello.txt");
    t.remove("src/alias.rs");
    t.remove("docs/guide.md");
    t.remove("docs");
    t.write("tmp-old", 0, b"old\n");
    t.write("tmp-new", 0, b"new\n");
    t.rename("tmp-new", "tmp-old");
    t.write("unicod\u{e9}.txt", 0, "caf\u{e9}\n".as_bytes());
    t.write("open-at-commit", 0, b"open\n");
    t.unlink_open("open-at-commit");
    drop(t);
    let done = rig.commit();
    assert!(done.history.is_some(), "{:?}", done.history);

    // An independent Workspace bound to the committed Branch, read over NFS,
    // equals the host tree path for path and byte for byte.
    let expected = tree::oracle(&host);
    let view = rig.view([77; 32]);
    let viewer = rig.serve_view(TcpListener::bind("127.0.0.1:0").unwrap(), &view, UID, GID);
    let mut v = Client::connect(viewer.local_addr(), UID, GID);
    let (paths, _, identities) = tree::walk(&mut v, &expected, 4096, (UID, GID));
    assert_eq!(paths, expected.len());
    let hello = fs::metadata(host.join("hello-alias")).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(identities[&hello.ino()].len(), 1, "both names, one inode");
    drop(v);
    viewer.stop();
    rig.close_view(view);
    assert_eq!(OK, 0);
    drop(client);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[derive(Default)]
struct JobCounts {
    observe: std::sync::atomic::AtomicU64,
    mutate: std::sync::atomic::AtomicU64,
    close_file: std::sync::atomic::AtomicU64,
    forget: std::sync::atomic::AtomicU64,
}
impl JobCounts {
    fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.observe.load(Ordering::Acquire),
            self.mutate.load(Ordering::Acquire),
            self.close_file.load(Ordering::Acquire),
            self.forget.load(Ordering::Acquire),
        )
    }
}
struct CountingMount {
    inner: Arc<dyn layerfs_vfs::ports::mount::MountServices>,
    counts: Arc<JobCounts>,
}
struct CountingRequest {
    inner: Arc<dyn layerfs_vfs::ports::mount::RequestServices>,
    counts: Arc<JobCounts>,
}
impl layerfs_vfs::ports::mount::MountServices for CountingMount {
    fn request(
        &self,
        fence: &layerfs_vfs::ports::mount::Fence,
    ) -> Result<
        Arc<dyn layerfs_vfs::ports::mount::RequestServices>,
        layerfs_vfs::ports::mount::ServiceError,
    > {
        Ok(Arc::new(CountingRequest {
            inner: self.inner.request(fence)?,
            counts: self.counts.clone(),
        }))
    }
}
impl layerfs_vfs::ports::mount::RequestServices for CountingRequest {
    fn directory_visit(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        handle: u64,
        read: layerfs_overlay::KernelDirectoryRead,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Arc<layerfs_vfs::KernelDirectoryWindow>>,
    > {
        self.inner.directory_visit(mount, serial, handle, read)
    }
    fn directory_attributes(
        &self,
        scope: layerfs_overlay::KernelDirectoryAttributeScope,
        candidates: Vec<layerfs_overlay::KernelDirectoryAttributeCandidate>,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Vec<layerfs_overlay::KernelDirectoryAttribute>>,
    > {
        self.inner.directory_attributes(scope, candidates)
    }
    fn publish_cookies(
        &self,
        offer: layerfs_overlay::KernelCookieOffer,
        names: Vec<layerfs_vfs::NameBytes>,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.inner.publish_cookies(offer, names)
    }
    fn close_directory(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        handle: u64,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.inner.close_directory(mount, serial, handle)
    }
    fn read_visit(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        handle: Option<u64>,
        offset: u64,
        length: u32,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Arc<layerfs_vfs::KernelWindow>>,
    > {
        self.inner.read_visit(mount, serial, handle, offset, length)
    }
    fn close_file(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        handle: u64,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.counts.close_file.fetch_add(1, Ordering::AcqRel);
        self.inner.close_file(mount, serial, handle)
    }
    fn provider_failure(
        &self,
    ) -> Result<
        Option<layerfs_vfs::ports::mount::ServiceError>,
        layerfs_vfs::ports::mount::ServiceError,
    > {
        self.inner.provider_failure()
    }
    fn failed_base_read(
        &self,
        step: layerfs_vfs::ports::mount::ServiceError,
    ) -> layerfs_vfs::ports::mount::ServiceError {
        self.inner.failed_base_read(step)
    }
    fn observe_visit(
        &self,
        mount: layerfs_overlay::KernelMount,
        request: u64,
        serial: u64,
        handle: Option<u64>,
        operation: layerfs_vfs::KernelReadOperation,
        facts: Arc<layerfs_vfs::VisitFacts>,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Arc<layerfs_vfs::KernelReadOutcome>>,
    > {
        self.counts.observe.fetch_add(1, Ordering::AcqRel);
        self.inner
            .observe_visit(mount, request, serial, handle, operation, facts)
    }
    fn base(&self) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::BaseView> {
        self.inner.base()
    }
    fn mutate_visit(
        &self,
        request: layerfs_vfs::KernelVisitRequest,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<
        '_,
        layerfs_vfs::ports::mount::ServiceReply<Arc<layerfs_vfs::KernelMutationOutcome>>,
    > {
        self.counts.mutate.fetch_add(1, Ordering::AcqRel);
        self.inner.mutate_visit(request)
    }
    fn recognize(
        &self,
        serial: u64,
        offset: u64,
        data: layerfs_vfs::WriteData,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::WriteData> {
        self.inner.recognize(serial, offset, data)
    }
    fn forget(
        &self,
        mount: layerfs_overlay::KernelMount,
        serial: u64,
        count: u64,
        lookup_owner: Option<u64>,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.counts.forget.fetch_add(1, Ordering::AcqRel);
        self.inner.forget(mount, serial, count, lookup_owner)
    }
    fn reserve_serial(
        &self,
    ) -> Result<Result<u64, layerfs_vfs::requests::Declined>, layerfs_vfs::ports::mount::ServiceError>
    {
        self.inner.reserve_serial()
    }
    fn reply_attempted(
        &self,
        publication: layerfs_overlay::Publication,
    ) -> layerfs_vfs::ports::mount::ServiceFuture<'_, layerfs_vfs::ports::mount::ServiceReply<()>>
    {
        self.inner.reply_attempted(publication)
    }
}

#[test]
fn create_write_remove_and_apple_double_avoid_redundant_owner_jobs_and_orphans() {
    let base = temp("job-counts");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let counts = Arc::new(JobCounts::default());
    let services = Arc::new(CountingMount {
        inner: Arc::new(Mounted(rig.bound.clone())),
        counts: counts.clone(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = rig.export_services(listener, services, UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");

    // Warm the root directory's base facts with one initial MKDIR+RMDIR so
    // subsequent single-visit assertions measure resident steady-state jobs.
    let warm = c.mkdir(&root, b"warm", 0o755).unwrap();
    assert!(warm.directory.before.is_some() && warm.directory.after.is_some());
    let warm_rm = c.rmdir(&root, b"warm").unwrap();
    assert!(warm_rm.before.is_some() && warm_rm.after.is_some());

    // 1. CREATE opens an implicit writable handle in the same visit and
    //    carries wcc_data from the transaction with 0 observe_visit calls.
    let before = counts.snapshot();
    let made = c.touch(&root, b"single.txt", 0o644).unwrap();
    assert!(made.directory.before.is_some() && made.directory.after.is_some());
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 1, before.2, before.3),
        "CREATE: 1 mutate_visit, 0 observe_visit, 0 close_file, 0 forget"
    );
    assert_eq!((server.held().files, server.held().lookups), (1, 1));

    // 2. SETATTR carries wcc_data from the transaction with 0 observe_visit calls.
    let before = counts.snapshot();
    let chmod = Set {
        mode: Some(0o600),
        ..Set::default()
    };
    let wcc = c.setattr(&made.handle, chmod, None).unwrap();
    assert!(wcc.before.is_some() && wcc.after.is_some());
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 1, before.2, before.3),
        "SETATTR: 1 mutate_visit, 0 observe_visit"
    );

    // 3. WRITE reuses the implicit writable handle from CREATE (0 open_file
    //    observe_visit) and carries wcc_data with 0 extra getattr calls.
    let before = counts.snapshot();
    let (written, _, _, wcc) = c.write(&made.handle, 0, b"payload").unwrap();
    assert_eq!(written, 7);
    assert!(wcc.before.is_some() && wcc.after.is_some());
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 1, before.2, before.3),
        "WRITE: 1 mutate_visit, 0 observe_visit"
    );

    // 4. AppleDouble companion changing lifecycle (CREATE, WRITE, SETATTR,
    //    REMOVE) never mutates the engine (0 mutate_visit). A `._` name the
    //    view holds is an ordinary Workspace file, so CREATE and REMOVE of a
    //    name ask the view once each (1 observe_visit, a LOOKUP that finds
    //    nothing) and WRITE and SETATTR of the companion serial ask nothing;
    //    a LOOKUP of an absent companion is that one LOOKUP too. The reply's
    //    directory attributes come from the facts the export already had.
    let before = counts.snapshot();
    let ad = c.touch(&root, b"._single.txt", 0o644).unwrap();
    // The directory's wcc_data is not a hole: a companion changes nothing in
    // the directory it names, so both halves answer from the facts the export
    // already had. A missing post-operation half makes the macOS client drop
    // the directory's cached attributes and GETATTR it again for a later
    // entry, which is the regression this cache removes.
    let pre = ad
        .directory
        .before
        .as_ref()
        .expect("a companion CREATE answers the directory's pre-op attributes");
    let post = ad
        .directory
        .after
        .as_ref()
        .expect("a companion CREATE answers the directory's post-op attributes");
    assert_eq!(
        pre.0, post.size,
        "a companion changes nothing in its directory"
    );
    let (ad_written, _, _, ad_wcc) = c.write(&ad.handle, 0, b"xattr").unwrap();
    assert_eq!(ad_written, 5);
    assert!(ad_wcc.before.is_some() && ad_wcc.after.is_some());
    let ad_set = c.setattr(&ad.handle, chmod, None).unwrap();
    assert!(ad_set.before.is_some() && ad_set.after.is_some());
    let ad_rm = c.remove(&root, b"._single.txt").unwrap();
    assert!(
        ad_rm.before.is_some() && ad_rm.after.is_some(),
        "a companion REMOVE answers the directory's pre- and post-op attributes"
    );
    assert_eq!(
        counts.snapshot(),
        (before.0 + 2, before.1, before.2, before.3),
        "AppleDouble CREATE+WRITE+SETATTR+REMOVE: 2 view LOOKUPs, 0 mutate_visit"
    );
    assert_eq!(c.lookup(&root, b"._single.txt").map(|_| ()), Err(NOENT));
    assert_eq!(
        counts.snapshot(),
        (before.0 + 3, before.1, before.2, before.3),
        "an absent AppleDouble LOOKUP asks the view once and mutates nothing"
    );

    // 5. REMOVE drops the last link and retires the synthetic kernel's file
    //    and lookup custody inside the publishing transaction: 1 mutate_visit,
    //    0 observe_visit (no existing() lookup), 0 close_file, 0 forget, and
    //    0 fake orphans in the overlay.
    let before = counts.snapshot();
    let rm_wcc = c.remove(&root, b"single.txt").unwrap();
    assert!(rm_wcc.before.is_some() && rm_wcc.after.is_some());
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 1, before.2, before.3),
        "REMOVE: 1 mutate_visit, 0 observe_visit, 0 close_file, 0 forget"
    );
    assert_eq!((server.held().files, server.held().lookups), (0, 0));
    let resources = rig
        .bound
        .operation()
        .unwrap()
        .overlay()
        .resources()
        .unwrap();
    assert_eq!(resources.open.orphan_files, 0, "no fake orphan created");
    assert_eq!(resources.open.file_handles, 0);
    assert_eq!(
        resources.open.file_custody, 1,
        "only the root mount reference remains"
    );

    // 6. FILES_HELD (1024) holds > 256 created+written files without LRU
    //    close_file evictions, and removing them issues 0 close_file/forget.
    let before = counts.snapshot();
    for i in 0..300 {
        let name = format!("batch-{i}");
        let f = c.touch(&root, name.as_bytes(), 0o644).unwrap();
        c.write(&f.handle, 0, b"x").unwrap();
    }
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 600, before.2, before.3),
        "300 files created+written: 600 mutate_visit, 0 observe_visit, 0 close_file evictions"
    );
    assert_eq!(server.held().files, 300);
    for i in 0..300 {
        let name = format!("batch-{i}");
        c.remove(&root, name.as_bytes()).unwrap();
    }
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 900, before.2, before.3),
        "300 files removed: 300 mutate_visit, 0 observe_visit, 0 close_file, 0 forget"
    );
    assert_eq!((server.held().files, server.held().lookups), (0, 0));

    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

/// What `git commit` does to `.git/index`: write the new index to
/// `.git/index.lock`, `fsync` it (COMMIT, proc 21), rename it over `.git/index`
/// (RENAME, proc 14). Neither procedure reads an attribute of its own, and the
/// replaced inode gives back the export's custody inside the renaming job
/// instead of being detached as an orphan of the export's own references.
#[test]
fn rename_over_an_existing_target_and_commit_avoid_redundant_owner_jobs_and_orphans() {
    let base = temp("rename-commit");
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let counts = Arc::new(JobCounts::default());
    let services = Arc::new(CountingMount {
        inner: Arc::new(Mounted(rig.bound.clone())),
        counts: counts.clone(),
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = rig.export_services(listener, services, UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");

    // Warm the root directory's base facts so each assertion below measures
    // the resident steady state of one publishing job.
    let warm = c.mkdir(&root, b"warm", 0o755).unwrap();
    assert!(warm.directory.before.is_some() && warm.directory.after.is_some());
    c.rmdir(&root, b"warm").unwrap();

    // The index the next commit replaces, then the lock file it writes.
    let index = c.touch(&root, b"index", 0o644).unwrap();
    c.write(&index.handle, 0, b"old index").unwrap();
    let before = counts.snapshot();
    let lock = c.touch(&root, b"index.lock", 0o644).unwrap();
    let (written, _, _, _) = c.write(&lock.handle, 0, b"new index contents").unwrap();
    assert_eq!(written, 18);
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 2, before.2, before.3),
        "CREATE + WRITE: 1 mutate_visit each, 0 observe_visit"
    );

    // COMMIT (proc 21) answers from the facts this export last published for
    // the file through its own descriptor: no owner job at all.
    let before = counts.snapshot();
    assert_eq!(c.commit(&lock.handle), Ok(server.verifier()));
    assert_eq!(counts.snapshot(), before, "COMMIT: 0 engine owner jobs");

    // RENAME over the existing index: one publishing job, no source or
    // destination lookup, and both halves of wcc_data come from it.
    let root_id = c.getattr(&root).unwrap().fileid;
    let before = counts.snapshot();
    let (from_wcc, to_wcc) = c.rename(&root, b"index.lock", &root, b"index").unwrap();
    assert!(from_wcc.before.is_some() && from_wcc.after.is_some());
    assert_eq!(from_wcc.before, to_wcc.before, "one directory, one window");
    assert_eq!(
        (from_wcc.after.unwrap().fileid, to_wcc.after.unwrap().fileid),
        (root_id, root_id)
    );
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 1, before.2, before.3),
        "RENAME: 1 mutate_visit, 0 observe_visit, 0 close_file, 0 forget"
    );

    // The moved inode keeps its identity and content; the replaced one is
    // gone with its handle.
    let (moved, moved_attr) = c.lookup(&root, b"index").unwrap();
    assert_eq!(moved_attr.fileid, lock.attr.fileid);
    assert_eq!(moved_attr.size, 18);
    assert_eq!(c.read_all(&moved, 4096), b"new index contents");
    assert_eq!(c.getattr(&index.handle), Err(STALE), "the replaced inode");
    assert_eq!(c.lookup(&root, b"index.lock").map(|_| ()), Err(NOENT));

    // The export gave back the replaced inode's descriptor and reference in
    // the renaming job: only the moved file is still held, and no orphan
    // domain row was ever created for the replaced one.
    assert_eq!((server.held().files, server.held().lookups), (1, 1));
    let resources = rig
        .bound
        .operation()
        .unwrap()
        .overlay()
        .resources()
        .unwrap();
    assert_eq!(resources.open.orphan_files, 0, "no fake orphan created");

    // A plain rename into another directory is one job too, and the moved
    // inode's handle keeps working under its new parent.
    let docs = c.lookup(&root, b"docs").unwrap().0;
    let before = counts.snapshot();
    c.rename(&root, b"index", &docs, b"index").unwrap();
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 1, before.2, before.3),
        "cross-directory RENAME: 1 mutate_visit, 0 observe_visit"
    );
    assert_eq!(c.getattr(&moved).unwrap().fileid, lock.attr.fileid);
    assert_eq!(
        c.lookup(&docs, b"index").unwrap().1.fileid,
        lock.attr.fileid
    );
    assert_eq!(c.lookup(&root, b"index").map(|_| ()), Err(NOENT));

    // Renaming one name of an inode over another name of the same inode
    // publishes no binding: the inode keeps what it had. The reply still
    // answers both halves of the directory's wcc_data from the window the job
    // read, so the client keeps its cached attributes of that directory.
    // `src/lib.rs` and `src/alias.rs` are two names of one inode.
    let src = c.lookup(&root, b"src").unwrap().0;
    c.lookup(&src, b"lib.rs").unwrap();
    c.lookup(&src, b"alias.rs").unwrap();
    let before = counts.snapshot();
    let (from_wcc, to_wcc) = c.rename(&src, b"alias.rs", &src, b"lib.rs").unwrap();
    assert!(
        from_wcc.before.is_some() && from_wcc.after.is_some(),
        "a same-inode RENAME answers the directory's pre- and post-op attributes"
    );
    assert!(
        to_wcc.before.is_some() && to_wcc.after.is_some(),
        "and the destination half of a same-directory move"
    );
    assert_eq!(from_wcc.before, to_wcc.before, "one directory, one window");
    assert_eq!(
        counts.snapshot(),
        (before.0, before.1 + 1, before.2, before.3),
        "a same-inode RENAME: 1 mutate_visit, 0 observe_visit"
    );

    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}
