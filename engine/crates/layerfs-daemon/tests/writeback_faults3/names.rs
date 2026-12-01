//! Kernel names that go stale or are missing. (a) A merge renames the
//! directory above files the writeback Workspace holds open and dirty; then
//! the Workspace renames, unlinks and links those files locally and commits
//! with them still open and dirty: every byte must land at its live path.
//! (b) A regular file the kernel references with no recorded name (its only
//! looked-up name unlinked while a second hard link was never looked up),
//! changed by a merge: the merge must refuse, or install with the merged
//! size visible through every route; never a stale cached size.
use crate::{
    commit_through, conflict_of, del, diff, head_tree, live_conflict, mutating::path_only, outcome,
    put, ren, rig, rig::root, rw, set, view_tree,
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

fn dir_tree(source: &Path) {
    fs::create_dir(source.join("dir")).unwrap();
    for name in ["x", "y", "w", "z"] {
        fs::write(source.join(format!("dir/{name}")), format!("base-{name}\n")).unwrap();
    }
    fs::write(source.join("other.txt"), b"other\n").unwrap();
}

#[test]
fn upstream_directory_rename_with_open_dirty_files() {
    let rig = rig::Rig::built("wb3-stale-dir", dir_tree);
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let ma = root(&a).to_path_buf();
    // A: three files open and dirty under dir/, a fourth only looked up.
    let fx = rw(&ma.join("dir/x"));
    let fy = rw(&ma.join("dir/y"));
    let fw = rw(&ma.join("dir/w"));
    put(&fx, 7, b"A-x-1\n");
    put(&fy, 7, b"A-y-1\n");
    put(&fw, 7, b"A-w-1\n");
    let _ = fs::metadata(ma.join("dir/z")).unwrap();
    // B: changes z and renames dir -> dir2, publishes.
    fs::write(root(&b).join("dir/z"), b"B-z\n").unwrap();
    fs::rename(root(&b).join("dir"), root(&b).join("dir2")).unwrap();
    let pushed = crate::bounded_commit(&rig, b.token, "stale_dir: B");
    assert!(pushed.is_ok(), "{}", outcome(&pushed));
    let mut model = head_tree(&rig);
    set(&mut model, "dir2/x", b"base-x\nA-x-1\n");
    set(&mut model, "dir2/y", b"base-y\nA-y-1\n");
    set(&mut model, "dir2/w", b"base-w\nA-w-1\n");
    let mut problems = Vec::new();
    // A's first Commit merges the rename with x, y, w open and dirty.
    let (first, answers) = commit_through(&rig, a.token, 4, "stale_dir: merge");
    println!(
        "WB3 stale_dir: merge answers {answers:?} conflict {:?}",
        conflict_of(&first)
    );
    if first.is_err() || conflict_of(&first).is_some() {
        problems.push(format!("merge of the rename: {answers:?}"));
    } else {
        let head = diff(&head_tree(&rig), &model);
        let view = diff(&view_tree(&a), &model);
        problems.extend(head.into_iter().map(|l| format!("merge head: {l}")));
        problems.extend(view.into_iter().map(|l| format!("merge view: {l}")));
    }
    // Local name churn at the live paths, then more dirty bytes, Commit
    // with every descriptor still open.
    let renamed = fs::rename(ma.join("dir2/x"), ma.join("dir2/x-ren"));
    let unlinked = fs::remove_file(ma.join("dir2/y"));
    let linked = fs::hard_link(ma.join("dir2/w"), ma.join("dir2/w-link"));
    println!("WB3 stale_dir: rename {renamed:?} unlink {unlinked:?} link {linked:?}");
    put(&fx, 13, b"A-x-2\n");
    put(&fy, 13, b"A-y-2\n");
    put(&fw, 13, b"A-w-2\n");
    if renamed.is_ok() && unlinked.is_ok() && linked.is_ok() {
        ren(&mut model, "dir2/x", "dir2/x-ren");
        set(&mut model, "dir2/x-ren", b"base-x\nA-x-1\nA-x-2\n");
        del(&mut model, "dir2/y");
        set(&mut model, "dir2/w", b"base-w\nA-w-1\nA-w-2\n");
        set(&mut model, "dir2/w-link", b"base-w\nA-w-1\nA-w-2\n");
    } else {
        problems.push("local name churn refused".into());
    }
    let (second, answers) = commit_through(&rig, a.token, 2, "stale_dir: open and dirty");
    println!("WB3 stale_dir: second answers {answers:?}");
    if second.is_err() {
        problems.push(format!(
            "Commit with open dirty files: {}",
            crate::refusal_text(&second)
        ));
    } else {
        let head = diff(&head_tree(&rig), &model);
        crate_report("stale_dir second", &head);
        problems.extend(head.into_iter().map(|l| format!("second head: {l}")));
    }
    drop((fx, fy, fw));
    let (third, answers) = commit_through(&rig, a.token, 2, "stale_dir: closed");
    println!("WB3 stale_dir: third answers {answers:?}");
    if third.is_ok() {
        let head = diff(&head_tree(&rig), &model);
        let view = diff(&view_tree(&a), &model);
        crate_report("stale_dir third head", &head);
        problems.extend(head.into_iter().map(|l| format!("third head: {l}")));
        problems.extend(view.into_iter().map(|l| format!("third view: {l}")));
    } else {
        problems.push(format!("Commit after close: {answers:?}"));
    }
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    assert!(problems.is_empty(), "stale names: {problems:#?}");
    rig.finish();
}

fn crate_report(what: &str, lines: &[String]) {
    println!("WB3 {what}: {} difference(s)", lines.len());
    for line in lines.iter().take(20) {
        println!("WB3 {what}:   {line}");
    }
}

fn link_tree(source: &Path) {
    fs::create_dir(source.join("n")).unwrap();
    fs::write(source.join("n/one"), b"v0\n").unwrap();
    fs::hard_link(source.join("n/one"), source.join("n/two")).unwrap();
    fs::write(source.join("n/other"), b"o\n").unwrap();
}
const MERGED: &[u8] = b"v0\nB1\n";

/// What A sees of `n/two` through a fresh open, and through `held`.
fn sizes(a: &Path, held: Option<&File>) -> String {
    let mut fresh = Vec::new();
    let opened = File::open(a.join("n/two")).map(|mut f| {
        let size = f.metadata().unwrap().len();
        f.read_to_end(&mut fresh).unwrap();
        size
    });
    let through = held.map(|f| f.metadata().map(|m| (m.len(), m.nlink())));
    format!(
        "stat(n/two) {:?} read {:?}; held fstat {through:?}",
        opened,
        String::from_utf8_lossy(&fresh)
    )
}
/// Judges a merged install: n/two must show the merged size and bytes.
fn installed_view(a: &Path, held: Option<&File>, what: &str, problems: &mut Vec<String>) {
    let text = sizes(a, held);
    println!("WB3 {what}: {text}");
    let size = fs::metadata(a.join("n/two")).map(|m| m.len());
    let bytes = fs::read(a.join("n/two"));
    if size.as_ref().ok() != Some(&(MERGED.len() as u64)) || bytes.as_deref().ok() != Some(MERGED) {
        problems.push(format!("{what}: stale view after install: {text}"));
    }
    if let Some(Ok(m)) = held.map(|f| f.metadata()) {
        if m.len() != MERGED.len() as u64 {
            problems.push(format!(
                "{what}: stale size through the held descriptor: {}",
                m.len()
            ));
        }
    }
}

fn nameless(label: &str, o_path: bool) {
    let rig = rig::Rig::built(label, link_tree);
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let ma = root(&a).to_path_buf();
    // A: a reference to n/one (read descriptor or O_PATH), its pages and
    // size cached, then n/one unlinked: the kernel references the file and
    // no recorded name reaches it; n/two was never looked up here.
    let held = if o_path {
        path_only(&ma.join("n/one"))
    } else {
        let mut f = File::open(ma.join("n/one")).unwrap();
        let mut seen = Vec::new();
        f.read_to_end(&mut seen).unwrap();
        assert_eq!(seen, b"v0\n");
        f
    };
    fs::remove_file(ma.join("n/one")).unwrap();
    // B: appends through the never-looked-up name and publishes.
    let mut f = fs::OpenOptions::new()
        .append(true)
        .open(root(&b).join("n/two"))
        .unwrap();
    f.write_all(b"B1\n").unwrap();
    drop(f);
    let pushed = crate::bounded_commit(&rig, b.token, "nameless: B");
    assert!(pushed.is_ok(), "{}", outcome(&pushed));
    let mut problems = Vec::new();
    let first = crate::bounded_commit(&rig, a.token, "nameless: merge, reference held");
    let refused = live_conflict(&first);
    println!(
        "WB3 {label}: first {} live_conflict {refused:?}",
        crate::refusal_text(&first)
    );
    match refused {
        Some(true) => problems.push("published, not installed with the reference held".into()),
        Some(false) => {}
        None if first.is_ok() => {
            installed_view(&ma, Some(&held), "installed while held", &mut problems)
        }
        None => problems.push(format!("merge: {}", crate::refusal_text(&first))),
    }
    // A's view before the install must still be its own base.
    if refused.is_some() {
        println!("WB3 {label}: before install {}", sizes(&ma, Some(&held)));
    }
    drop(held);
    let (second, answers) = commit_through(&rig, a.token, 4, "nameless: after release");
    println!("WB3 {label}: after release {answers:?}");
    if second.is_ok() && conflict_of(&second).is_none() {
        installed_view(&ma, None, "after release", &mut problems);
        let head = head_tree(&rig);
        if head.contains_key("n/one") || head.get("n/two").map(|e| e.1.as_slice()) != Some(MERGED) {
            problems.push(format!(
                "head: n/one {:?} n/two {:?}",
                head.get("n/one"),
                head.get("n/two")
            ));
        }
    } else {
        problems.push(format!("Commit after release: {answers:?}"));
    }
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    assert!(problems.is_empty(), "{label}: {problems:#?}");
    rig.finish();
}

#[test]
fn nameless_open_descriptor_merge() {
    nameless("wb3-nameless-open", false);
}

#[test]
fn nameless_o_path_merge() {
    nameless("wb3-nameless-opath", true);
}
