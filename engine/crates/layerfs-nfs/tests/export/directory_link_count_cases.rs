//! Acceptance (layerfs-project#469 Step 5): over loopback NFSv3 every live
//! directory reports `nlink == 1` (the root, a parent of child directories,
//! nested empty directories, inherited and local, before and after a Commit),
//! a regular file's hard-link count stays exact, and `rmdir` of a non-empty
//! directory is still refused (the `entries` count, not a child-directory
//! count, decides it). Only public protocol calls.
use crate::client;
use crate::rig;
use client::{Client, NOTEMPTY};
use std::{fs, net::TcpListener, path::PathBuf, time::Duration};

const UID: u32 = 501;
const GID: u32 = 20;

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "layerfs-nfs-dirlinks-{}-{label}",
        std::process::id()
    ))
}

/// Inherited directories: `a` has two child directories, `a/b` one, and
/// `a/b/c`, `a/d` and `empty` none. `a/file` has a second name `a/alias`.
fn source(tree: &std::path::Path) {
    fs::create_dir_all(tree.join("a/b/c")).unwrap();
    fs::create_dir_all(tree.join("a/d")).unwrap();
    fs::create_dir_all(tree.join("empty")).unwrap();
    fs::create_dir_all(tree.join("full")).unwrap();
    fs::write(tree.join("a/file"), b"file\n").unwrap();
    fs::hard_link(tree.join("a/file"), tree.join("a/alias")).unwrap();
    fs::write(tree.join("full/only"), b"only\n").unwrap();
    fs::write(tree.join("top"), b"top\n").unwrap();
}

#[track_caller]
fn live(c: &mut Client, root: &[u8], path: &str, what: &str) {
    let (handle, looked) = c.walk_to(root, path).unwrap();
    let fetched = c.getattr(&handle).unwrap();
    assert_eq!(
        (looked.nlink, fetched.nlink),
        (1, 1),
        "{what}: live directory {path:?} must report nlink 1 (never 2 or 2 + subdirs)"
    );
}

#[test]
fn directory_link_count_cases_over_nfs() {
    let base = temp("cases");
    drop(fs::remove_dir_all(&base));
    let tree = base.join("tree");
    source(&tree);
    let rig = rig::Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    let server = rig.export(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID, false);
    let mut c = Client::connect(server.local_addr(), UID, GID);
    let root = c.mnt("/");

    // Inherited: the root, a parent of two child directories, a parent of
    // one, and nested empty directories.
    for path in ["", "a", "a/b", "a/b/c", "a/d", "empty", "full"] {
        live(&mut c, &root, path, "inherited");
    }
    // READDIRPLUS shows the same count for every directory it lists.
    let (entries, _) = c.list(&root, 64 * 1024, true);
    let dirs: Vec<_> = entries
        .iter()
        .filter(|entry| entry.name != b"." && entry.name != b"..")
        .filter_map(|entry| entry.attr.as_ref().map(|attr| (entry, attr)))
        .filter(|(_, attr)| attr.kind == 2)
        .collect();
    assert_eq!(dirs.len(), 3, "a, empty, full");
    for (entry, attr) in dirs {
        assert_eq!(attr.nlink, 1, "READDIRPLUS {:?}", entry.name);
    }

    // Regular files keep their exact hard-link counts.
    let (file, file_attr) = c.walk_to(&root, "a/file").unwrap();
    assert_eq!(file_attr.nlink, 2, "a/file has two names");
    assert_eq!(c.walk_to(&root, "a/alias").unwrap().1.nlink, 2);
    assert_eq!(c.walk_to(&root, "top").unwrap().1.nlink, 1);
    let (a, _) = c.walk_to(&root, "a").unwrap();
    assert_eq!(c.link(&file, &a, b"third").unwrap().nlink, 3);
    assert_eq!(c.getattr(&file).unwrap().nlink, 3);
    live(&mut c, &root, "a", "after a hard link");

    // Local directories: mkdir -p n/m1 n/m2 and one in an inherited parent.
    let n = c.mkdir(&root, b"n", 0o755).unwrap();
    c.mkdir(&n.handle, b"m1", 0o755).unwrap();
    c.mkdir(&n.handle, b"m2", 0o755).unwrap();
    let (b, _) = c.walk_to(&root, "a/b").unwrap();
    c.mkdir(&b, b"local", 0o755).unwrap();
    for path in ["", "n", "n/m1", "n/m2", "a", "a/b", "a/b/local"] {
        live(&mut c, &root, path, "after mkdir");
    }

    // A non-empty directory is refused, whether it holds only child
    // directories, only a file, or is inherited with both.
    assert_eq!(c.rmdir(&root, b"n").map(|_| ()), Err(NOTEMPTY), "n");
    assert_eq!(c.rmdir(&root, b"full").map(|_| ()), Err(NOTEMPTY), "full");
    assert_eq!(c.rmdir(&root, b"a").map(|_| ()), Err(NOTEMPTY), "a");
    let (empty, _) = c.walk_to(&root, "empty").unwrap();
    c.touch(&empty, b"made", 0o644).unwrap();
    assert_eq!(c.rmdir(&root, b"empty").map(|_| ()), Err(NOTEMPTY), "empty");
    // Emptied, each goes, and the parents stay at 1.
    c.rmdir(&n.handle, b"m1").unwrap();
    assert_eq!(c.rmdir(&root, b"n").map(|_| ()), Err(NOTEMPTY), "n/m2");
    c.rmdir(&n.handle, b"m2").unwrap();
    c.rmdir(&root, b"n").unwrap();
    c.remove(&empty, b"made").unwrap();
    c.rmdir(&root, b"empty").unwrap();
    let (d_parent, _) = c.walk_to(&root, "a").unwrap();
    c.rmdir(&d_parent, b"d").unwrap();
    for path in ["", "a", "a/b", "a/b/c", "a/b/local", "full"] {
        live(&mut c, &root, path, "after rmdir");
    }

    // A rename of a directory changes no count.
    let (abc_parent, _) = c.walk_to(&root, "a/b").unwrap();
    c.rename(&abc_parent, b"c", &root, b"moved").unwrap();
    for path in ["", "a", "a/b", "moved"] {
        live(&mut c, &root, path, "after rename");
    }

    // A Commit of these changes keeps every live directory at 1.
    rig.commit();
    for path in ["", "a", "a/b", "a/b/local", "moved", "full"] {
        live(&mut c, &root, path, "after Commit");
    }
    assert_eq!(c.getattr(&file).unwrap().nlink, 3, "after Commit");

    drop(c);
    let released = server.stop();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    drop(fs::remove_dir_all(&base));
}
