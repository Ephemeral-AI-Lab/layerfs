//! The drain's recorded kernel names under name churn: a rename over an
//! open file's name, a cross-directory rename of a tree holding open files,
//! a hard link made after open with the original unlinked and the alias
//! renamed, and a READDIRPLUS listing of a 1,100-entry directory followed by
//! a Commit (and a merge) with one entry open.
use crate::{
    absent, bounded_commit, commit_ok, file, live_conflict, outcome, put, rig, rig::root, rw,
    same_bytes, tree_of,
};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    process::Command,
    time::Instant,
};

/// (a) `victim` open for writing, its only name; `other` renamed over it:
/// the open file is unlinked, so its bytes are not committed and the Commit
/// is not refused. (b) `victim2` open with a second name `keep` made by
/// `link` after the open; `other2` renamed over `victim2`: the drain must
/// find the file through `keep`, with the bytes written after the rename.
#[test]
fn rename_over_open_name() {
    let rig = rig::Rig::new("wb2-rename-over");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let victim = rw(&mount.join("victim"));
    put(&victim, 0, b"victim-bytes-unsynced");
    fs::write(mount.join("other"), b"other-bytes").unwrap();
    fs::rename(mount.join("other"), mount.join("victim")).unwrap();
    put(&victim, 0, b"VICTIM-after-rename!!");

    let victim2 = rw(&mount.join("victim2"));
    put(&victim2, 0, b"v2-part1;");
    fs::hard_link(mount.join("victim2"), mount.join("keep")).unwrap();
    fs::write(mount.join("other2"), b"other2-bytes").unwrap();
    fs::rename(mount.join("other2"), mount.join("victim2")).unwrap();
    put(&victim2, 9, b"v2-part2-after-rename");

    let tree = commit_ok(&rig, ready.token, "rename_over: both open");
    same_bytes(file(&tree, "victim"), b"other-bytes", "victim is other");
    same_bytes(file(&tree, "victim2"), b"other2-bytes", "victim2 is other2");
    same_bytes(
        file(&tree, "keep"),
        b"v2-part1;v2-part2-after-rename",
        "keep holds the open file's unsynced bytes",
    );
    absent(&tree, "other");
    absent(&tree, "other2");
    drop((victim, victim2));
    let tree = commit_ok(&rig, ready.token, "rename_over: closed");
    same_bytes(file(&tree, "victim"), b"other-bytes", "victim after close");
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A new tree `t/` with open files at two depths and an open base file in
/// `src/deep/a/b/c/`: `t` moves to `dst/moved` and `src/deep` to
/// `elsewhere/deep2` (cross-directory renames) while written and open. The
/// Commit holds every byte at the new names; more writes, close, Commit.
#[test]
fn cross_directory_tree_rename() {
    let rig = rig::Rig::new("wb2-tree-rename");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    fs::create_dir_all(mount.join("t/x/y")).unwrap();
    let f1 = rw(&mount.join("t/f1"));
    let f2 = rw(&mount.join("t/x/y/f2"));
    let leaf = rw(&mount.join("src/deep/a/b/c/leaf.txt"));
    put(&f1, 0, b"f1-one;");
    put(&f2, 0, b"f2-one;");
    put(&leaf, 5, b"leaf-one;");
    fs::create_dir(mount.join("dst")).unwrap();
    fs::create_dir(mount.join("elsewhere")).unwrap();
    fs::rename(mount.join("t"), mount.join("dst/moved")).unwrap();
    fs::rename(mount.join("src/deep"), mount.join("elsewhere/deep2")).unwrap();
    put(&f1, 7, b"f1-two;");
    put(&f2, 7, b"f2-two;");
    put(&leaf, 14, b"leaf-two;");
    let tree = commit_ok(&rig, ready.token, "tree_rename: open");
    same_bytes(file(&tree, "dst/moved/f1"), b"f1-one;f1-two;", "f1");
    same_bytes(file(&tree, "dst/moved/x/y/f2"), b"f2-one;f2-two;", "f2");
    same_bytes(
        file(&tree, "elsewhere/deep2/a/b/c/leaf.txt"),
        b"leaf\nleaf-one;leaf-two;",
        "leaf",
    );
    absent(&tree, "t/f1");
    absent(&tree, "src/deep/a/b/c/leaf.txt");
    put(&f2, 14, b"f2-three");
    drop((f1, f2, leaf));
    let tree = commit_ok(&rig, ready.token, "tree_rename: closed");
    same_bytes(
        file(&tree, "dst/moved/x/y/f2"),
        b"f2-one;f2-two;f2-three",
        "f2 closed",
    );
    rig.harness.unmount(&ready);
    rig.finish();
}

/// `orig` created and written through an open descriptor; `link(orig,
/// alias)`; `unlink(orig)`; `alias` renamed into a new directory; more
/// writes. The file is linked only under a name the kernel learned through
/// LINK and RENAME, never LOOKUP.
#[test]
fn hard_link_after_open_original_unlinked_alias_renamed() {
    let rig = rig::Rig::new("wb2-link-after-open");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let fd = rw(&mount.join("orig"));
    put(&fd, 0, b"part-one;");
    fs::hard_link(mount.join("orig"), mount.join("alias")).unwrap();
    fs::remove_file(mount.join("orig")).unwrap();
    fs::create_dir(mount.join("sub")).unwrap();
    fs::rename(mount.join("alias"), mount.join("sub/alias2")).unwrap();
    put(&fd, 9, b"part-two;");
    let tree = commit_ok(&rig, ready.token, "link_after_open: open");
    same_bytes(file(&tree, "sub/alias2"), b"part-one;part-two;", "alias2");
    absent(&tree, "orig");
    absent(&tree, "alias");
    put(&fd, 18, b"part-three");
    drop(fd);
    let tree = commit_ok(&rig, ready.token, "link_after_open: closed");
    same_bytes(
        file(&tree, "sub/alias2"),
        b"part-one;part-two;part-three",
        "alias2 closed",
    );
    rig.harness.unmount(&ready);
    rig.finish();
}

/// Many listing replies of 4 KiB, more names than an overlay page of 1,024
/// rows, and three owner jobs of at most 512 serials.
const BIG: usize = 1100;

fn big_tree(source: &std::path::Path) {
    rig::base_tree(source);
    fs::create_dir(source.join("big")).unwrap();
    for n in 0..BIG {
        fs::write(source.join(format!("big/f{n:05}")), b"base\n").unwrap();
    }
}

/// `ls -l` of a 1,100-entry directory (READDIRPLUS: every entry gets a
/// kernel lookup and a recorded name), then one entry open for writing
/// while another Workspace appends to a different entry and commits. The
/// writeback Workspace's Commit (a merge over a file referenced only by
/// READDIRPLUS) must install with the merged size in view or refuse
/// cleanly, and the open entry's unsynced bytes must be committed.
#[test]
fn readdirplus_huge_directory_then_commit() {
    let started = Instant::now();
    let rig = rig::Rig::built("wb2-readdirplus", big_tree);
    println!("WB2 readdirplus: rig built in {:?}", started.elapsed());
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let listed = Instant::now();
    let ls = Command::new("ls")
        .args(["-l", "big"])
        .current_dir(root(&a))
        .output()
        .unwrap();
    assert!(ls.status.success());
    let lines = String::from_utf8_lossy(&ls.stdout).lines().count();
    println!(
        "WB2 readdirplus: ls -l {lines} lines in {:?}",
        listed.elapsed()
    );
    let open = rw(&root(&a).join("big/f00600"));
    put(&open, 5, b"A-unsynced\n");
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(root(&b).join("big/f00001"))
            .unwrap();
        f.write_all(b"B-append\n").unwrap();
    }
    commit_ok(&rig, b.token, "readdirplus: B appends f00001");
    let done = bounded_commit(&rig, a.token, "readdirplus: A merge, f00600 open");
    let view = root(&a).join("big/f00001");
    match live_conflict(&done) {
        Some(published) => {
            println!("WB2 readdirplus: merge refused LiveConflict (published={published})");
            assert!(
                !published,
                "published, not installed with no late reference"
            );
        }
        None => {
            let done = done.unwrap_or_else(|f| panic!("{}", crate::short(&f)));
            let tree = tree_of(&rig, &done, "readdirplus").expect("no content conflict");
            same_bytes(
                file(&tree, "big/f00600"),
                b"base\nA-unsynced\n",
                "open entry",
            );
            let size = fs::metadata(&view).unwrap().len();
            assert_eq!(size, 14, "merged size of f00001 in A's view (stale)");
            same_bytes(
                &fs::read(&view).unwrap(),
                b"base\nB-append\n",
                "f00001 view",
            );
        }
    }
    drop(open);
    let done = bounded_commit(&rig, a.token, "readdirplus: after close");
    println!("WB2 readdirplus: after close -> {}", outcome(&done));
    let tree = tree_of(
        &rig,
        &done.unwrap_or_else(|f| panic!("{}", crate::short(&f))),
        "x",
    )
    .expect("no conflict");
    same_bytes(
        file(&tree, "big/f00600"),
        b"base\nA-unsynced\n",
        "closed entry",
    );
    same_bytes(
        file(&tree, "big/f00001"),
        b"base\nB-append\n",
        "merged entry",
    );
    assert_eq!(
        fs::metadata(&view).unwrap().len(),
        14,
        "view after second Commit"
    );
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    rig.finish();
}
