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
                    let mut text = String::new();
                    let mut start = 1i64;
                    loop {
                        let read = call(
                            opened,
                            "file.read",
                            vec![
                                branch(),
                                path(&full),
                                ("startLine", SdkValue::Int(start)),
                                ("endLine", SdkValue::Int(1_000_000)),
                            ],
                        );
                        text.push_str(read.get_text("text").unwrap_or_default());
                        match read.get("nextLine") {
                            Some(SdkValue::Int(next)) => start = *next,
                            _ => break,
                        }
                    }
                    text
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

/// Checks path by path in both directions: a source inode maps to exactly
/// one copied inode (no split group) and two source inodes never map to one
/// copied inode (no collapsed group), even when bytes are equal.
fn assert_same_hardlink_partition(src: &BTreeMap<String, i64>, dst: &BTreeMap<String, i64>) {
    assert_eq!(src.len(), dst.len(), "file count differs");
    let mut s2d = BTreeMap::new();
    let mut d2s = BTreeMap::new();
    for (path, s_ino) in src {
        let d_ino = dst[path];
        if let Some(prev) = s2d.insert(*s_ino, d_ino) {
            assert_eq!(prev, d_ino, "hard-link group split at {path}");
        }
        if let Some(prev) = d2s.insert(d_ino, *s_ino) {
            assert_eq!(prev, *s_ino, "unrelated inodes collapsed at {path}");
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

// Surviving-behaviour guard (tests.md section 1): keeping hard-link groups private to each copy
// and keeping copied inodes separate from source and other copies holds on main too; these
// checks pass unchanged on main before this refactor and pin that surviving contract.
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
    // One leading file plus 600 pairs (1,201 names): `p0511_a` is sorted
    // 0-based index 1,023 (last of listing page 1 of 1,024) and `p0511_b` is
    // index 1,024 (first of page 2), so that hard-link pair spans pages.
    std::fs::create_dir(source.join("paged")).unwrap();
    std::fs::write(source.join("paged/a000_first"), b"lead").unwrap();
    for i in 0..600 {
        let a = source.join(format!("paged/p{i:04}_a"));
        std::fs::write(&a, b"").unwrap();
        std::fs::hard_link(&a, source.join(format!("paged/p{i:04}_b"))).unwrap();
    }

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

    // An individual multiply linked file is a single-file root: two copies
    // get two fresh inodes, neither the source's nor each other's.
    let tree_ino = file_inodes(&opened, "/tree");
    for to in ["/solo_hl1", "/solo_hl2"] {
        call(
            &opened,
            "file.cp",
            vec![branch(), ("from", t("/tree/g1/a1")), ("to", t(to))],
        );
    }
    let hl1 = call(&opened, "file.stat", vec![branch(), path("/solo_hl1")])
        .get_int("inode")
        .unwrap();
    let hl2 = call(&opened, "file.stat", vec![branch(), path("/solo_hl2")])
        .get_int("inode")
        .unwrap();
    assert_ne!(hl1, hl2);
    assert_ne!(hl1, tree_ino["/g1/a1"]);
    assert_ne!(hl2, tree_ino["/g1/a1"]);

    // Aliases outside the copied subtree: /tree/g2 holds two names of a1 and
    // /tree/g2/sub/a2's sibling aliases outside; /tree/g1 holds one name of
    // a1 while its other two names lie outside /tree/g1.
    for (from, to, at) in [
        ("/tree/g2", "/g2_live", None),
        ("/tree/g2", "/g2_at", Some("main")),
        ("/tree/g1", "/g1_only", None),
    ] {
        let mut fields = vec![branch(), ("from", t(from)), ("to", t(to))];
        if let Some(a) = at {
            fields.push(("at", t(a)));
        }
        let r = call(&opened, "file.cp", fields);
        assert_eq!(r.get_text("kind"), Some("Committed"), "{r:?}");
        assert_eq!(walk(&opened, to), walk(&opened, from), "walk of {to}");
    }
    let g2_live = file_inodes(&opened, "/g2_live");
    let g2_at = file_inodes(&opened, "/g2_at");
    assert_eq!(g2_live["/a3"], g2_live["/sub/a2"]);
    assert_eq!(g2_at["/a3"], g2_at["/sub/a2"]);
    disjoint_inodes(&g2_live, &g2_at, "g2 live copy vs at copy");
    let g1_only = file_inodes(&opened, "/g1_only");
    assert_ne!(g1_only["/a1"], tree_ino["/g1/a1"]);
    for other in ["/cp_one", "/cp_at", "/tree"] {
        let ino = file_inodes(&opened, other);
        assert_ne!(ino["/g1/a1"], g2_live["/a3"]);
        assert_ne!(ino["/g1/a1"], g2_at["/a3"]);
    }

    // Listing-page boundary with hard links in both modes.
    let paged_src = file_inodes(&opened, "/paged");
    assert_eq!(paged_src.len(), 1201);
    assert_eq!(
        paged_src["/p0511_a"], paged_src["/p0511_b"],
        "p0511 hard-link pair must straddle the 1,024-name page boundary"
    );
    for (to, at) in [("/paged_live", None), ("/paged_at", Some("main"))] {
        let mut fields = vec![branch(), ("from", t("/paged")), ("to", t(to))];
        if let Some(a) = at {
            fields.push(("at", t(a)));
        }
        call(&opened, "file.cp", fields);
        assert_eq!(walk(&opened, to), walk(&opened, "/paged"));
        let got = file_inodes(&opened, to);
        assert_same_hardlink_partition(&paged_src, &got);
        disjoint_inodes(&paged_src, &got, "paged copy vs source");
    }
    disjoint_inodes(
        &file_inodes(&opened, "/paged_live"),
        &file_inodes(&opened, "/paged_at"),
        "paged live copy vs at copy",
    );

    // Independent copies in one file.apply batch, both source modes.
    let cp_change = |to: &str, at: Option<&str>| {
        let mut m = vec![
            ("op".to_owned(), t("cp")),
            ("from".to_owned(), t("/tree")),
            ("to".to_owned(), t(to)),
        ];
        if let Some(a) = at {
            m.push(("at".to_owned(), t(a)));
        }
        SdkValue::Map(m)
    };
    let applied = call(
        &opened,
        "file.apply",
        vec![
            branch(),
            (
                "changes",
                SdkValue::List(vec![
                    cp_change("/batch_live", None),
                    cp_change("/batch_at", Some("main")),
                ]),
            ),
        ],
    );
    assert_eq!(applied.get_text("kind"), Some("Committed"), "{applied:?}");
    for to in ["/batch_live", "/batch_at"] {
        assert_eq!(walk(&opened, to), orig_walk);
        let got = file_inodes(&opened, to);
        assert_same_hardlink_partition(&tree_ino, &got);
        disjoint_inodes(&tree_ino, &got, "batch copy vs original");
        for other in ["/cp_one", "/cp_at"] {
            disjoint_inodes(&got, &file_inodes(&opened, other), "batch independence");
        }
    }
    disjoint_inodes(
        &file_inodes(&opened, "/batch_live"),
        &file_inodes(&opened, "/batch_at"),
        "two copies in one batch must not share inodes",
    );

    // Overwrite: a file over a file keeps the target inode (`refill`); a
    // file over a directory removes the directory and creates a new inode.
    call(
        &opened,
        "file.apply",
        vec![
            branch(),
            (
                "changes",
                SdkValue::List(vec![
                    SdkValue::map([
                        ("op", t("write")),
                        ("path", t("/over_f")),
                        ("content", t("old")),
                    ]),
                    SdkValue::map([("op", t("mkdir")), ("path", t("/over_d"))]),
                ]),
            ),
        ],
    );
    let over_ino_before = call(&opened, "file.stat", vec![branch(), path("/over_f")])
        .get_int("inode")
        .unwrap();
    for (to, expect_old_ino) in [("/over_f", true), ("/over_d", false)] {
        let r = call(
            &opened,
            "file.cp",
            vec![
                branch(),
                ("from", t("/tree/g1/b1")),
                ("to", t(to)),
                ("overwrite", SdkValue::Bool(true)),
            ],
        );
        assert_eq!(r.get_text("kind"), Some("Committed"), "{r:?}");
        let st = call(&opened, "file.stat", vec![branch(), path(to)]);
        assert_eq!(st.get_text("type"), Some("file"));
        assert_eq!(
            call(&opened, "file.read", vec![branch(), path(to)]).get_text("text"),
            Some("beta")
        );
        if expect_old_ino {
            assert_eq!(
                st.get_int("inode").unwrap(),
                over_ino_before,
                "refill keeps inode"
            );
        }
    }

    // Failure followed by retry in both modes: refused `Exists` leaves no
    // map state behind, and a retry in a fresh destination is clean.
    for at in [None, Some("main")] {
        let mut fields = vec![branch(), ("from", t("/tree")), ("to", t("/cp_one"))];
        if let Some(a) = at {
            fields.push(("at", t(a)));
        }
        let failed = opened.call("file.cp", fields);
        assert!(
            failed.as_ref().is_err_and(|e| e.starts_with("Exists")),
            "{failed:?}"
        );
        let to = if at.is_some() {
            "/retry_at"
        } else {
            "/retry_live"
        };
        let mut retry = vec![branch(), ("from", t("/tree")), ("to", t(to))];
        if let Some(a) = at {
            retry.push(("at", t(a)));
        }
        call(&opened, "file.cp", retry);
        assert_eq!(walk(&opened, to), orig_walk);
        let got = file_inodes(&opened, to);
        assert_same_hardlink_partition(&tree_ino, &got);
        disjoint_inodes(&tree_ino, &got, "retry vs original");
        disjoint_inodes(
            &got,
            &file_inodes(&opened, "/cp_one"),
            "retry vs earlier copy",
        );
    }

    // Same-batch `rm` drops `a2`'s live namespace_refs from 3 to 1 before two
    // `cp` calls read it: each copy must make its own fresh inode (map skips
    // namespace_refs == 1), distinct from the remaining source name's inode.
    // Done in an isolated copy `/rm_base` so later checks on `/tree` still hold.
    call(
        &opened,
        "file.cp",
        vec![branch(), ("from", t("/tree")), ("to", t("/rm_base"))],
    );
    let rm_base_ino = call(
        &opened,
        "file.stat",
        vec![branch(), path("/rm_base/g2/sub/a2")],
    )
    .get_int("inode")
    .unwrap();
    let sub_walk_before = walk(&opened, "/rm_base/g2/sub");
    let applied_rm_cp = call(
        &opened,
        "file.apply",
        vec![
            branch(),
            (
                "changes",
                SdkValue::List(vec![
                    SdkValue::map([("op", t("rm")), ("path", t("/rm_base/g1/a1"))]),
                    SdkValue::map([("op", t("rm")), ("path", t("/rm_base/g2/a3"))]),
                    SdkValue::map([
                        ("op", t("cp")),
                        ("from", t("/rm_base/g2/sub")),
                        ("to", t("/cp_after_rm_one")),
                    ]),
                    SdkValue::map([
                        ("op", t("cp")),
                        ("from", t("/rm_base/g2/sub")),
                        ("to", t("/cp_after_rm_two")),
                    ]),
                ]),
            ),
        ],
    );
    assert_eq!(
        applied_rm_cp.get_text("kind"),
        Some("Committed"),
        "{applied_rm_cp:?}"
    );
    let remain_ino = call(
        &opened,
        "file.stat",
        vec![branch(), path("/rm_base/g2/sub/a2")],
    )
    .get_int("inode")
    .unwrap();
    let one_ino = call(
        &opened,
        "file.stat",
        vec![branch(), path("/cp_after_rm_one/a2")],
    )
    .get_int("inode")
    .unwrap();
    let two_ino = call(
        &opened,
        "file.stat",
        vec![branch(), path("/cp_after_rm_two/a2")],
    )
    .get_int("inode")
    .unwrap();
    assert_eq!(remain_ino, rm_base_ino);
    assert_ne!(
        one_ino, remain_ino,
        "rm+cp after nlink drops to 1 must copy inode"
    );
    assert_ne!(two_ino, remain_ino, "second rm+cp must also copy inode");
    assert_ne!(
        one_ino, two_ino,
        "two copies in one batch must not share map"
    );
    assert_eq!(walk(&opened, "/cp_after_rm_one"), sub_walk_before);
    assert_eq!(walk(&opened, "/cp_after_rm_two"), sub_walk_before);

    // Hidden entry that is an alias of a visible file is not copied, and the
    // visible alias is still copied as an independent inode.
    call(
        &opened,
        "project.hide_path",
        vec![("path", t("/tree/g2/sub/a2"))],
    );
    call(
        &opened,
        "file.cp",
        vec![branch(), ("from", t("/tree/g2")), ("to", t("/cp_hid"))],
    );
    assert!(opened
        .call("file.stat", vec![branch(), path("/cp_hid/sub/a2")])
        .is_err());
    let vis_ino = call(&opened, "file.stat", vec![branch(), path("/cp_hid/a3")])
        .get_int("inode")
        .unwrap();
    assert_ne!(vis_ino, tree_ino["/g1/a1"]);
    assert_eq!(
        call(&opened, "file.read", vec![branch(), path("/cp_hid/a3")]).get_text("text"),
        Some("alpha")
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

/// Deterministic SplitMix64 generator; no external crate.
fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e3779b97f4a7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}

/// Random-input hard-link layouts across 12 seeds in one Store: each seed
/// builds `/src_s` and `/out_s` sharing inodes across many names, nested
/// directories, symlinks and varied file sizes (empty, small, over one
/// 128 KiB stream window). Each layout is copied both live and `at: main`,
/// both for `/src_s` and for one of its subdirectories, and the copy must
/// match `from` entry by entry (including hard-link references inside the
/// walk) while sharing no inode with the source, `/out_s` or any other copy.
// Random-input guard (tests.md section 1 and storage random-input check): compares seeded
// hard-link layouts against path-by-path group and independence checks that also hold on main;
// these checks pass unchanged on main before this refactor and pin that surviving contract.
fn random_hardlink_scenario(store: &mut Store) {
    let source = store.dir.join("source_random_hl");
    if source.exists() {
        std::fs::remove_dir_all(&source).unwrap();
    }
    let seeds: [u64; 12] = [
        1, 7, 19, 42, 99, 1234, 9999, 65535, 1_000_003, 77, 314159, 271828,
    ];
    let sizes = [0usize, 1, 17, 4096, 70_000, 150_000];
    for seed in seeds {
        let mut st = seed;
        let sroot = source.join(format!("src_{seed}"));
        let oroot = source.join(format!("out_{seed}"));
        for d in 0..4 {
            std::fs::create_dir_all(sroot.join(format!("d{d}"))).unwrap();
        }
        for d in 0..2 {
            std::fs::create_dir_all(oroot.join(format!("o{d}"))).unwrap();
        }
        let mut pool: Vec<std::path::PathBuf> = Vec::new();
        for k in 0..48u32 {
            let target_dir = if next_u64(&mut st) % 4 == 0 {
                oroot.join(format!("o{}", next_u64(&mut st) % 2))
            } else {
                sroot.join(format!("d{}", next_u64(&mut st) % 4))
            };
            let name = format!("n{k:03}_{}", next_u64(&mut st) % 1000);
            let p = target_dir.join(name);
            if next_u64(&mut st) % 100 < 62 && !pool.is_empty() {
                let pick = (next_u64(&mut st) as usize) % pool.len();
                std::fs::hard_link(&pool[pick], &p).unwrap();
            } else {
                let sz = sizes[(next_u64(&mut st) as usize) % sizes.len()];
                let fill = b'a' + (next_u64(&mut st) % 26) as u8;
                let mut data = vec![b'\n'; sz];
                for (i, b) in data.iter_mut().enumerate() {
                    if i % 64 != 63 {
                        *b = fill;
                    }
                }
                std::fs::write(&p, &data).unwrap();
                pool.push(p);
            }
        }
        for s in 0..3 {
            let sub = format!("d{}", next_u64(&mut st) % 4);
            std::os::unix::fs::symlink(
                format!("../{sub}/"),
                sroot.join(format!("d{s}")).join(format!("sym{s}")),
            )
            .unwrap();
        }
    }
    store.init(&source, &mut |_, _| {});
    let opened = store.open("hl-rand");
    rt::fork_work(&opened);
    let mut forbidden: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
    for seed in seeds {
        for dir in [format!("/src_{seed}"), format!("/out_{seed}")] {
            for inode in file_inodes(&opened, &dir).values() {
                forbidden.insert(*inode);
            }
        }
    }
    let mut dst_sets: Vec<std::collections::BTreeSet<i64>> = Vec::new();
    for seed in seeds {
        let from_all = format!("/src_{seed}");
        let from_sub = format!("/src_{seed}/d{}", seed % 4);
        for (from, tag) in [(from_all, "all"), (from_sub, "sub")] {
            let expect_walk = walk(&opened, &from);
            let expect_count = file_inodes(&opened, &from).len();
            for at_mode in [false, true] {
                let to = format!("/cp_{tag}_{}_{seed}", if at_mode { "at" } else { "ws" });
                let mut fields = vec![branch(), ("from", t(&from)), ("to", t(&to))];
                if at_mode {
                    fields.push(("at", t("main")));
                }
                let r = call(&opened, "file.cp", fields);
                assert_eq!(r.get_text("kind"), Some("Committed"), "{r:?}");
                assert_eq!(walk(&opened, &to), expect_walk, "walk mismatch for {to}");
                let got = file_inodes(&opened, &to);
                assert_eq!(got.len(), expect_count, "file count for {to}");
                let cur: std::collections::BTreeSet<i64> = got.values().copied().collect();
                assert!(
                    cur.is_disjoint(&forbidden),
                    "copy {to} shares inode with a source or outside alias"
                );
                for prev in &dst_sets {
                    assert!(
                        cur.is_disjoint(prev),
                        "copies {to} and an earlier copy share inodes"
                    );
                }
                dst_sets.push(cur);
            }
        }
    }
    assert_eq!(dst_sets.len(), seeds.len() * 4);
    opened.stop();
}

#[test]
fn sqlite_file_cp_random_hardlinks() {
    let mut store = Store::sqlite("w5hlrand-sqlite");
    random_hardlink_scenario(&mut store);
}

#[test]
fn postgresql_file_cp_random_hardlinks() {
    let _turn = rt::postgresql_turn();
    let Some(mut store) = Store::postgresql("w5hlrand") else {
        return;
    };
    random_hardlink_scenario(&mut store);
}
