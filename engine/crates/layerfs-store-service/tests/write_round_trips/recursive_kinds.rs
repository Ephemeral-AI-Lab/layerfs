//! #818 W5 (lane W): recursive `rm` and `cp` take each listed page's kinds
//! from one demand and still copy and remove exactly what they did. A mixed
//! tree (files, nested directories, a symlink to a file and one to a
//! directory, two hard links, a path `project.hide_path` hides) is copied
//! and removed; a directory of 1,100 files (over the listing page of 1,024)
//! is copied and then removed in an `file.apply` that first adds entries in
//! the private overlay (kinds the overlay answers). The copy keeps names,
//! types, modes, sizes, contents, symlink targets and hard links; the
//! hidden path is not copied. Runs on SQLite, and on PostgreSQL with
//! `LAYERFS_TEST_POSTGRES_URL` (NOT_RUN without it).
use crate::rt;

use layerfs_protocol::sdk::SdkValue;
use rt::{branch_arg as branch, path_arg as path, t, Opened, Store};
use std::collections::BTreeMap;

/// One entry of a walked tree: type, mode, size (a link's target length),
/// file text, and the path of an earlier entry with its inode (hard links).
type Entry = (String, i64, i64, String, Option<String>);

fn call(opened: &Opened, method: &str, fields: Vec<(&str, SdkValue)>) -> SdkValue {
    opened
        .call(method, fields)
        .unwrap_or_else(|refusal| panic!("{method}: {refusal}"))
}

/// The entries of `dir`, every page of `file.list`.
fn listed(opened: &Opened, dir: &str) -> Vec<(String, String, i64)> {
    let (mut out, mut position) = (Vec::new(), SdkValue::Null);
    loop {
        let mut fields = vec![branch(), path(dir), ("pageSize", SdkValue::Int(1000))];
        if !matches!(position, SdkValue::Null) {
            fields.push(("pagePos", position.clone()));
        }
        let page = call(opened, "file.list", fields);
        let Some(SdkValue::List(items)) = page.get("items") else {
            panic!("no items: {page:?}");
        };
        for item in items {
            out.push((
                item.get_text("path").unwrap().to_owned(),
                item.get_text("type").unwrap().to_owned(),
                item.get_int("inode").unwrap(),
            ));
        }
        match page.get("nextPagePos") {
            None | Some(SdkValue::Null) => return out,
            Some(next) => position = next.clone(),
        }
    }
}

/// The tree under `root`, keyed by path relative to it.
fn walk(opened: &Opened, root: &str) -> BTreeMap<String, Entry> {
    let (mut out, mut inodes) = (BTreeMap::new(), BTreeMap::<i64, String>::new());
    let mut stack = vec![root.to_owned()];
    while let Some(dir) = stack.pop() {
        for (full, kind, inode) in listed(opened, &dir) {
            let relative = full[root.len()..].to_owned();
            let stat = call(opened, "file.stat", vec![branch(), path(&full)]);
            let body = match kind.as_str() {
                "file" => {
                    let read = call(opened, "file.read", vec![branch(), path(&full)]);
                    read.get_text("text").unwrap_or_default().to_owned()
                }
                _ => String::new(),
            };
            if kind == "dir" {
                stack.push(full.clone());
            }
            let linked = (kind == "file")
                .then(|| inodes.get(&inode).cloned())
                .flatten();
            inodes.entry(inode).or_insert_with(|| relative.clone());
            let mode = stat.get_int("mode").unwrap();
            let size = stat.get_int("size").unwrap();
            out.insert(relative, (kind, mode, size, body, linked));
        }
    }
    out
}

fn build(source: &std::path::Path) {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let mix = source.join("mix");
    std::fs::create_dir_all(mix.join("sub/deeper")).unwrap();
    std::fs::create_dir_all(mix.join("empty")).unwrap();
    std::fs::create_dir_all(mix.join("hide/inner")).unwrap();
    for (name, text) in [
        ("a.txt", "a\n"),
        ("sub/b.txt", "b\n"),
        ("sub/deeper/c.txt", "c\n"),
        ("hide/inner/gone.txt", "gone\n"),
        ("hide/kept.txt", "kept\n"),
    ] {
        std::fs::write(mix.join(name), text).unwrap();
    }
    std::fs::write(mix.join("run.sh"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(mix.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::hard_link(mix.join("a.txt"), mix.join("sub/a-link.txt")).unwrap();
    symlink("a.txt", mix.join("to-file")).unwrap();
    symlink("sub", mix.join("to-dir")).unwrap();
    let big = source.join("big");
    std::fs::create_dir_all(&big).unwrap();
    for n in 0..1100 {
        std::fs::write(big.join(format!("f{n:04}.txt")), format!("{n}\n")).unwrap();
    }
}

fn scenario(store: &mut Store) {
    let source = store.dir.join("source");
    build(&source);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("kinds");
    rt::fork_work(&opened);
    call(
        &opened,
        "project.hide_path",
        vec![("path", t("/mix/hide/inner"))],
    );

    // The copy keeps everything visible, and hides nothing it copied.
    let original = walk(&opened, "/mix");
    assert!(original.contains_key("/hide/kept.txt"), "{original:?}");
    assert!(!original.contains_key("/hide/inner"), "the hidden path");
    assert_eq!(original["/sub/a-link.txt"].4.as_deref(), Some("/a.txt"));
    assert_eq!(original["/to-dir"].0, "symlink");
    let copied = call(
        &opened,
        "file.cp",
        vec![branch(), ("from", t("/mix")), ("to", t("/copy"))],
    );
    assert_eq!(copied.get_text("kind"), Some("Committed"), "{copied:?}");
    assert_eq!(walk(&opened, "/copy"), original, "the copy of /mix");

    // The recursive remove takes the whole tree, the copy stays.
    let removed = call(
        &opened,
        "file.rm",
        vec![branch(), path("/mix"), ("recursive", SdkValue::Bool(true))],
    );
    assert_eq!(removed.get_text("kind"), Some("Committed"), "{removed:?}");
    let gone = opened.call("file.stat", vec![branch(), path("/mix")]);
    assert!(gone.is_err_and(|e| e.starts_with("NoSuchPath")), "/mix");
    assert_eq!(walk(&opened, "/copy"), original, "the copy stays");

    // Over one listing page: copy 1,100 files, then remove the original in
    // one apply after adding overlay entries (a file and nested directories).
    call(
        &opened,
        "file.cp",
        vec![branch(), ("from", t("/big")), ("to", t("/big2"))],
    );
    let copies = listed(&opened, "/big2");
    assert_eq!(copies.len(), 1100);
    assert!(copies.iter().all(|(_, kind, _)| kind == "file"));
    let change = |op: &str, path: &str| SdkValue::map([("op", t(op)), ("path", t(path))]);
    let mut write = change("write", "/big/zz/sub/new.txt");
    if let SdkValue::Map(fields) = &mut write {
        fields.push(("content".into(), t("new\n")));
    }
    let mut remove = change("rm", "/big");
    if let SdkValue::Map(fields) = &mut remove {
        fields.push(("recursive".into(), SdkValue::Bool(true)));
    }
    let applied = call(
        &opened,
        "file.apply",
        vec![
            branch(),
            (
                "changes",
                SdkValue::List(vec![change("mkdir", "/big/zz/sub"), write, remove]),
            ),
        ],
    );
    assert_eq!(applied.get_text("kind"), Some("Committed"), "{applied:?}");
    let gone = opened.call("file.stat", vec![branch(), path("/big")]);
    assert!(gone.is_err_and(|e| e.starts_with("NoSuchPath")), "/big");
    assert_eq!(listed(&opened, "/big2").len(), 1100);
    opened.stop();
}

fn file_inodes(opened: &Opened, root: &str) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_owned()];
    while let Some(dir) = stack.pop() {
        for (full, kind, inode) in listed(opened, &dir) {
            if kind == "dir" {
                stack.push(full);
            } else if kind == "file" {
                out.insert(full[root.len()..].to_owned(), inode);
            }
        }
    }
    out
}

fn assert_same_hardlink_partition(src: &BTreeMap<String, i64>, dst: &BTreeMap<String, i64>) {
    assert_eq!(src.len(), dst.len(), "file count differs");
    let paths: Vec<&String> = src.keys().collect();
    for (i, p) in paths.iter().enumerate() {
        for q in &paths[i..] {
            assert_eq!(
                src[*p] == src[*q],
                dst[*p] == dst[*q],
                "hard-link relation differs between {p} and {q}"
            );
        }
    }
}

fn disjoint_inodes(a: &BTreeMap<String, i64>, b: &BTreeMap<String, i64>, label: &str) {
    let left: std::collections::BTreeSet<i64> = a.values().copied().collect();
    for (path, inode) in b {
        assert!(
            !left.contains(inode),
            "{label}: {path} shares inode {inode}"
        );
    }
}

fn hardlink_partition_scenario(store: &mut Store) {
    let source = store.dir.join("source_hl");
    std::fs::create_dir_all(source.join("tree/g1")).unwrap();
    std::fs::create_dir_all(source.join("tree/g2/sub")).unwrap();
    std::fs::create_dir_all(source.join("tree/singles")).unwrap();
    std::fs::write(source.join("tree/g1/a1"), "alpha").unwrap();
    std::fs::hard_link(source.join("tree/g1/a1"), source.join("tree/g2/sub/a2")).unwrap();
    std::fs::hard_link(source.join("tree/g1/a1"), source.join("tree/g2/a3")).unwrap();
    std::fs::write(source.join("tree/g1/b1"), "beta").unwrap();
    std::fs::hard_link(source.join("tree/g1/b1"), source.join("tree/g2/b2")).unwrap();
    std::fs::write(source.join("tree/g1/empty"), "").unwrap();
    std::fs::hard_link(source.join("tree/g1/empty"), source.join("tree/g1/empty2")).unwrap();
    for n in 0..120 {
        let text = if n % 2 == 0 { "alpha" } else { "beta" };
        std::fs::write(source.join(format!("tree/singles/f{n:03}")), text).unwrap();
    }
    std::os::unix::fs::symlink("a1", source.join("tree/g1/sym")).unwrap();

    store.init(&source, &mut |_, _| {});
    let opened = store.open("hl-part");
    rt::fork_work(&opened);
    let orig_walk = walk(&opened, "/tree");
    let src_inodes = file_inodes(&opened, "/tree");
    assert_eq!(src_inodes["/g1/a1"], src_inodes["/g2/sub/a2"]);
    assert_eq!(src_inodes["/g1/a1"], src_inodes["/g2/a3"]);
    assert_eq!(src_inodes["/g1/b1"], src_inodes["/g2/b2"]);
    assert_eq!(src_inodes["/g1/empty"], src_inodes["/g1/empty2"]);
    assert_ne!(src_inodes["/g1/a1"], src_inodes["/g1/b1"]);
    assert_ne!(src_inodes["/g1/a1"], src_inodes["/g1/empty"]);
    assert_ne!(src_inodes["/g1/a1"], src_inodes["/singles/f000"]);
    assert_eq!(src_inodes.len(), 127, "127 file names in tree");
    assert_eq!(
        src_inodes
            .values()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        123,
        "123 distinct source inodes (3 hard-link groups + 120 single-name files)"
    );

    for to in ["/cp_one", "/cp_two"] {
        let r = call(
            &opened,
            "file.cp",
            vec![branch(), ("from", t("/tree")), ("to", t(to))],
        );
        assert_eq!(r.get_text("kind"), Some("Committed"), "{r:?}");
        let got_walk = walk(&opened, to);
        assert_eq!(got_walk, orig_walk, "walk of {to}");
        let dst_inodes = file_inodes(&opened, to);
        assert_same_hardlink_partition(&src_inodes, &dst_inodes);
        disjoint_inodes(&src_inodes, &dst_inodes, "copy vs original");
    }
    disjoint_inodes(
        &file_inodes(&opened, "/cp_one"),
        &file_inodes(&opened, "/cp_two"),
        "separate cp calls must not share map or inodes",
    );

    let r = call(
        &opened,
        "file.cp",
        vec![
            branch(),
            ("at", t("main")),
            ("from", t("/tree")),
            ("to", t("/cp_at")),
        ],
    );
    assert_eq!(r.get_text("kind"), Some("Committed"), "{r:?}");
    assert_eq!(walk(&opened, "/cp_at"), orig_walk, "walk of /cp_at");
    let at_inodes = file_inodes(&opened, "/cp_at");
    assert_same_hardlink_partition(&src_inodes, &at_inodes);
    disjoint_inodes(&src_inodes, &at_inodes, "at copy vs original");
    disjoint_inodes(
        &file_inodes(&opened, "/cp_one"),
        &at_inodes,
        "at copy vs cp_one",
    );

    for to in ["/solo_copy1", "/solo_copy2"] {
        call(
            &opened,
            "file.cp",
            vec![branch(), ("from", t("/tree/singles/f000")), ("to", t(to))],
        );
    }
    let s1 = call(&opened, "file.stat", vec![branch(), path("/solo_copy1")]);
    let s2 = call(&opened, "file.stat", vec![branch(), path("/solo_copy2")]);
    assert_ne!(
        s1.get("inode"),
        s2.get("inode"),
        "two copies of a single-name file must not share an inode"
    );
    opened.stop();
}

#[test]
fn sqlite_file_cp_keeps_hardlink_partitions_private() {
    let mut store = Store::sqlite("w5hlparts");
    hardlink_partition_scenario(&mut store);
}

#[test]
fn postgresql_file_cp_keeps_hardlink_partitions_private() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("w5hlpart") else {
        return;
    };
    hardlink_partition_scenario(&mut store);
}

#[test]
fn sqlite_recursive_rm_and_cp_by_page_kinds() {
    let mut store = Store::sqlite("w5-kinds-sqlite");
    scenario(&mut store);
}

#[test]
fn postgresql_recursive_rm_and_cp_by_page_kinds() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("w5kinds") else {
        return;
    };
    scenario(&mut store);
}
