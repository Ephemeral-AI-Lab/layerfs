//! Real kernel mounts: every live directory reports `st_nlink == 1` (never 2),
//! and a removed non-root directory that is still referenced reports `0`,
//! through ordinary syscalls of processes the daemon never registered.
#![cfg(target_os = "linux")]
use crate::fixture;
use crate::mounted;
use crate::mutating;
use mounted::COMMAND;
use mutating::{forced, harness, path_only, quiet, shell, unmounted};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

/// Both cached `lstat` and forced `statx` agree on `st_nlink == 1` for a live directory.
#[track_caller]
fn live_dir(directory: &Path, what: &str) {
    let cached = fs::symlink_metadata(directory).unwrap().nlink();
    let fetched = u64::from(forced(&path_only(directory)).unwrap().links);
    assert_eq!(
        (cached, fetched),
        (1, 1),
        "{what}: lstat and forced statx of {}",
        directory.display()
    );
}
/// Every live directory of the tree reports `st_nlink == 1`.
/// Returns the number of directories visited.
fn every(directory: &Path) -> u64 {
    let mut visited = 1;
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if fs::symlink_metadata(&path).unwrap().is_dir() {
            visited += every(&path);
        }
    }
    assert_eq!(
        fs::symlink_metadata(directory).unwrap().nlink(),
        1,
        "{}",
        directory.display()
    );
    visited
}

#[test]
fn every_live_directory_reports_one_link_and_removed_reports_zero() {
    let (f, h) = harness("-links");
    let ready = h.mount(2);
    let root = Path::new(&ready.directory);
    let at = |path: &str| {
        if path.is_empty() {
            root.to_path_buf()
        } else {
            root.join(path)
        }
    };

    // Committed directories report st_nlink == 1 regardless of child directories.
    for path in fixture::DIRS {
        live_dir(&at(path), "inherited");
    }
    assert_eq!(every(root), fixture::DIRS.len() as u64);

    // mkdir -p by an ordinary process that was never registered.
    let made = shell(
        COMMAND,
        &format!("cd {} && mkdir -p a/b/c a/d", root.display()),
    );
    assert!(made.status.success(), "{made:?}");
    for path in ["", "a", "a/b", "a/b/c", "a/d"] {
        live_dir(&at(path), "mkdir -p");
    }
    // Regular-file hard links keep exact nlink while directory stays 1.
    fs::write(at("a/file"), b"f").unwrap();
    fs::hard_link(at("a/file"), at("a/alias")).unwrap();
    std::os::unix::fs::symlink("b", at("a/to-b")).unwrap();
    assert_eq!(fs::symlink_metadata(at("a/file")).unwrap().nlink(), 2);
    assert_eq!(fs::symlink_metadata(at("a/alias")).unwrap().nlink(), 2);
    assert_eq!(fs::symlink_metadata(at("a/to-b")).unwrap().nlink(), 1);
    live_dir(&at("a"), "file, hard link and symlink");

    // rmdir, and a removed directory that is still referenced reports 0.
    fs::remove_dir(at("a/d")).unwrap();
    live_dir(&at("a"), "rmdir");
    let held = path_only(&at("a/b/c"));
    fs::remove_dir(at("a/b/c")).unwrap();
    live_dir(&at("a/b"), "rmdir of the last child directory");
    assert_eq!(forced(&held).unwrap().links, 0, "removed, still referenced");
    drop(held);

    // mv and rename-over keep live directories at 1.
    fs::rename(at("a/b"), at("x")).unwrap();
    for path in ["", "a", "x"] {
        live_dir(&at(path), "moved");
    }
    fs::create_dir(at("x/y")).unwrap();
    fs::create_dir(at("x/z")).unwrap();
    fs::rename(at("x/y"), at("x/w")).unwrap();
    fs::create_dir(at("a/t")).unwrap();
    fs::rename(at("x/z"), at("a/t")).unwrap();
    fs::create_dir(at("a/u")).unwrap();
    fs::rename(at("a/t"), at("a/u")).unwrap();

    // Mutations in inherited directories keep st_nlink == 1.
    fs::create_dir(at(".git/refs")).unwrap();
    fs::create_dir(at(".git/objects/bb")).unwrap();
    fs::remove_dir(at(".cache/empty")).unwrap();
    fs::rename(at("output/build"), at("node_modules/build")).unwrap();
    fs::remove_dir(at("output/empty")).unwrap();
    for path in [
        "",
        ".git",
        ".git/objects",
        ".cache",
        "output",
        "node_modules",
    ] {
        live_dir(&at(path), "inherited mutation");
    }

    let directories = every(root);
    assert_eq!(directories, 17);

    quiet(&h, ready.token);
    let work = h.status(ready.token).kernel.unwrap().work.unwrap();
    assert_eq!((work.retained, work.terminal), (0, 0));
    println!("MOUNTED_LINKS directories={directories} work={work:?}");
    unmounted(&h, &ready);
    h.stop();
    f.cleanup();
}
