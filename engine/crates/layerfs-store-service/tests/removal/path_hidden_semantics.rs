//! T5.8: hidden `rm`/`mv` sources and the glob `removed_count`.
//!
//! §4.3 says a `file.mv` from a hidden path is `NotFound` and a `file.rm` of
//! a hidden path is `NotFound`. This method table spells a missing path
//! `NoSuchPath`, so those two calls report exactly what a never-existing path
//! reports; `cp`-from and `edit` consult the base view and answer `Removed`.
//! A listing counts the hidden entries among its direct results; a glob counts
//! every hidden entry the pattern would return anywhere under its query root.
//! Both totals are page-independent and `removed_count` is on every page.
use crate::support;

use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use support::{items, paths, write, Fixture};

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn remove(fixture: &Fixture, path: &str) -> SdkValue {
    fixture.call("project.hide_path", vec![("path", text(path))])
}

fn read(fixture: &Fixture, branch: &str, path: &str) -> Result<SdkValue, SdkRefusal> {
    fixture.try_call(
        "file.read",
        vec![("branch", text(branch)), ("path", text(path))],
    )
}

/// The one `Removed` detail path and its frontier.
fn hidden_path(refusal: &SdkRefusal, path: &str) -> i64 {
    assert_eq!(refusal.code, "Removed", "{refusal:?}");
    let Some(SdkValue::List(hidden)) = refusal.detail.get("paths") else {
        panic!("no paths detail: {:?}", refusal.detail);
    };
    assert_eq!(hidden.len(), 1, "{refusal:?}");
    assert_eq!(hidden[0].get_text("path"), Some(path), "{refusal:?}");
    hidden[0].get_int("frontier_serial").unwrap()
}

fn glob(fixture: &Fixture, pattern: &str, path: &str) -> SdkValue {
    fixture.call(
        "file.glob",
        vec![
            ("branch", text("work")),
            ("pattern", text(pattern)),
            ("path", text(path)),
        ],
    )
}

fn paged_glob(fixture: &Fixture, pattern: &str, page: i64, page_size: i64) -> SdkValue {
    fixture.call(
        "file.glob",
        vec![
            ("branch", text("work")),
            ("pattern", text(pattern)),
            ("path", text("/")),
            ("page", SdkValue::Int(page)),
            ("pageSize", SdkValue::Int(page_size)),
        ],
    )
}

fn matched(value: &SdkValue) -> Vec<&str> {
    items(value)
        .iter()
        .map(|item| match item.get_text("path") {
            Some(path) => path,
            None => panic!("glob item has no path: {item:?}"),
        })
        .collect()
}

#[test]
fn hidden_rm_and_mv_sources_are_absent_while_cp_and_edit_are_removed() {
    let fixture = Fixture::new("t58-hidden-writes", |source| {
        fs::write(source.join("a.txt"), "a\n").unwrap();
        fs::write(source.join("b.txt"), "b\n").unwrap();
        fs::create_dir(source.join("d")).unwrap();
        fs::write(source.join("d/f.txt"), "f\n").unwrap();
        4
    });
    for branch in ["rm", "mv", "cp", "edit"] {
        fixture.fork(branch);
    }
    remove(&fixture, "/a.txt");
    remove(&fixture, "/d");

    // §4.3's `NotFound` for a hidden `rm`/`mv`-from is this wire spelling:
    // those calls read the private overlay, where a hidden path is already a
    // whiteout, and answer like a never-existing path (`NoSuchPath`).
    let refusal = fixture
        .try_call(
            "file.rm",
            vec![("branch", text("rm")), ("path", text("/a.txt"))],
        )
        .expect_err("hidden rm");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");
    let refusal = fixture
        .try_call(
            "file.mv",
            vec![
                ("branch", text("mv")),
                ("from", text("/a.txt")),
                ("to", text("/moved.txt")),
            ],
        )
        .expect_err("hidden mv source");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");

    // A hidden directory and its descendants are absent to `rm`/`mv` too.
    let refusal = fixture
        .try_call(
            "file.rm",
            vec![("branch", text("rm")), ("path", text("/d"))],
        )
        .expect_err("hidden directory rm");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");
    let refusal = fixture
        .try_call(
            "file.rm",
            vec![("branch", text("rm")), ("path", text("/d/f.txt"))],
        )
        .expect_err("hidden child rm");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");
    let refusal = fixture
        .try_call(
            "file.mv",
            vec![
                ("branch", text("mv")),
                ("from", text("/d/f.txt")),
                ("to", text("/moved.txt")),
            ],
        )
        .expect_err("hidden child mv source");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");

    // `cp`-from and `edit` consult the base tree, so a hidden source is
    // `Removed` with the governing path and frontier, not `NoSuchPath`.
    let refusal = fixture
        .try_call(
            "file.edit",
            vec![
                ("branch", text("edit")),
                ("path", text("/a.txt")),
                ("oldText", text("a")),
                ("newText", text("z")),
            ],
        )
        .expect_err("hidden edit");
    hidden_path(&refusal, "/a.txt");
    let refusal = fixture
        .try_call(
            "file.edit",
            vec![
                ("branch", text("edit")),
                ("path", text("/d/f.txt")),
                ("oldText", text("f")),
                ("newText", text("z")),
            ],
        )
        .expect_err("hidden child edit");
    hidden_path(&refusal, "/d/f.txt");
    let refusal = fixture
        .try_call(
            "file.cp",
            vec![
                ("branch", text("cp")),
                ("from", text("/a.txt")),
                ("to", text("/copy.txt")),
            ],
        )
        .expect_err("hidden cp source");
    hidden_path(&refusal, "/a.txt");
    let refusal = fixture
        .try_call(
            "file.cp",
            vec![
                ("branch", text("cp")),
                ("from", text("/d")),
                ("to", text("/copy")),
            ],
        )
        .expect_err("hidden cp directory");
    hidden_path(&refusal, "/d");

    // A genuinely absent path is still `NoSuchPath` for `cp`/`edit`: the
    // hidden and the absent cases stay distinguishable where the spec asks.
    let refusal = fixture
        .try_call(
            "file.edit",
            vec![
                ("branch", text("edit")),
                ("path", text("/missing")),
                ("oldText", text("a")),
                ("newText", text("z")),
            ],
        )
        .expect_err("absent edit");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");
    let refusal = fixture
        .try_call(
            "file.cp",
            vec![
                ("branch", text("cp")),
                ("from", text("/missing")),
                ("to", text("/copy")),
            ],
        )
        .expect_err("absent cp source");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");

    // A refused call leaves the branch and the destination untouched.
    assert_eq!(
        read(&fixture, "cp", "/copy.txt").unwrap_err().code,
        "NoSuchPath"
    );
    assert_eq!(
        read(&fixture, "mv", "/moved.txt").unwrap_err().code,
        "NoSuchPath"
    );
    assert_eq!(
        read(&fixture, "rm", "/b.txt").unwrap().get_text("text"),
        Some("b\n")
    );
    fixture.cleanup();
}

#[test]
fn glob_removed_count_counts_the_hidden_results_at_any_depth_on_every_page() {
    let fixture = Fixture::new("t58-glob-count", |source| {
        fs::write(source.join("a.txt"), "a\n").unwrap();
        fs::write(source.join("b.txt"), "b\n").unwrap();
        fs::create_dir(source.join("d")).unwrap();
        fs::write(source.join("d/f.txt"), "f\n").unwrap();
        fs::create_dir(source.join("d/sub")).unwrap();
        fs::write(source.join("d/sub/g.txt"), "g\n").unwrap();
        fs::create_dir(source.join("e")).unwrap();
        fs::write(source.join("e/h.txt"), "h\n").unwrap();
        8
    });
    fixture.fork("work");
    remove(&fixture, "/a.txt");
    remove(&fixture, "/d");

    // `/*` returns direct children only: the hidden file and directory are
    // omitted and counted, but the hidden entries below `/d` are not results
    // of this pattern and are not counted.
    let top = glob(&fixture, "/*", "/");
    assert_eq!(matched(&top), vec!["/b.txt", "/e"], "{top:?}");
    assert_eq!(top.get_int("removed_count"), Some(2), "{top:?}");

    // `/**` returns the whole queried subtree: every hidden entry the pattern
    // would return counts, including `/d`'s descendants at any depth.
    let all = glob(&fixture, "/**", "/");
    assert_eq!(matched(&all), vec!["/b.txt", "/e", "/e/h.txt"], "{all:?}");
    assert_eq!(all.get_int("removed_count"), Some(5), "{all:?}");

    // A pattern that names hidden descendants counts those two, not the
    // hidden directory itself (which this pattern does not match).
    let below = glob(&fixture, "/d/*", "/");
    assert!(matched(&below).is_empty(), "{below:?}");
    assert_eq!(below.get_int("removed_count"), Some(2), "{below:?}");

    // `removed_count` is present at 0 when the pattern matches no hidden entry.
    let visible_only = glob(&fixture, "/b*", "/");
    assert_eq!(matched(&visible_only), vec!["/b.txt"], "{visible_only:?}");
    assert_eq!(
        visible_only.get_int("removed_count"),
        Some(0),
        "{visible_only:?}"
    );

    // The count is page-independent: every page of the same glob reports the
    // same total while its items carry only the visible matches.
    let first = paged_glob(&fixture, "/**", 1, 2);
    assert_eq!(matched(&first), vec!["/b.txt", "/e"], "{first:?}");
    assert_eq!(first.get_int("removed_count"), Some(5), "{first:?}");
    let second = paged_glob(&fixture, "/**", 2, 2);
    assert_eq!(matched(&second), vec!["/e/h.txt"], "{second:?}");
    assert_eq!(second.get_int("removed_count"), Some(5), "{second:?}");
    fixture.cleanup();
}

/// Count parity guard. Twelve hidden directories, each with descendant markers, count each
/// hidden entry once. The markers are path-ordered, so a directory's marker
/// is processed before its descendants; the names include `hidden-1` and
/// `hidden-10`, a character-prefix pair that pins the `/` boundary.
#[test]
fn glob_hidden_count_counts_each_walked_hidden_directory_once() {
    let fixture = Fixture::new("t465-glob-walked", |source| {
        for index in 0..12 {
            let dir = format!("hidden-{index}");
            fs::create_dir(source.join(&dir)).unwrap();
            fs::write(source.join(&dir).join("inside.txt"), "x\n").unwrap();
            fs::create_dir(source.join(&dir).join("sub")).unwrap();
            fs::write(source.join(&dir).join("sub/deep.txt"), "y\n").unwrap();
        }
        fs::write(source.join("visible.txt"), "v\n").unwrap();
        49
    });
    fixture.fork("work");
    for index in 0..12 {
        let dir = format!("/hidden-{index}");
        // Descendant markers are also in the table; the count must not add
        // them twice.
        remove(&fixture, &format!("{dir}/inside.txt"));
        remove(&fixture, &format!("{dir}/sub/deep.txt"));
        remove(&fixture, &dir);
    }
    let all = glob(&fixture, "/**", "/");
    assert_eq!(matched(&all), vec!["/visible.txt"], "{all:?}");
    assert_eq!(all.get_int("removed_count"), Some(48), "{all:?}");
    fixture.cleanup();
}

#[test]
fn glob_hidden_count_uses_the_same_exclusion_on_every_page() {
    let fixture = Fixture::new("t58-glob-filtered-count", |source| {
        for dir in ["vendor", "hidden/vendor", "project/vendor"] {
            fs::create_dir_all(source.join(dir)).unwrap();
        }
        for file in [
            "a.txt",
            "z.txt",
            "only-hidden.txt",
            "vendor/root.txt",
            "hidden/keep.txt",
            "hidden/vendor/nested.txt",
            "project/vendor/marked.txt",
        ] {
            fs::write(source.join(file), "text\n").unwrap();
        }
        12
    });
    fixture.fork("work");
    for path in [
        "/only-hidden.txt",
        "/vendor",
        "/hidden",
        "/project/vendor/marked.txt",
    ] {
        remove(&fixture, path);
    }

    let all = glob(&fixture, "*.txt", "/");
    assert_eq!(matched(&all), vec!["/a.txt", "/z.txt"], "{all:?}");
    assert_eq!(all.get_int("removed_count"), Some(5), "{all:?}");

    let page = |after: Option<&str>| {
        let mut fields = vec![
            ("branch", text("work")),
            ("pattern", text("*.txt")),
            ("path", text("/")),
            ("exclude", text("vendor")),
            ("pageSize", SdkValue::Int(1)),
        ];
        if let Some(after) = after {
            fields.push(("afterPath", text(after)));
        }
        fixture.call("file.glob", fields)
    };
    let first = page(None);
    assert_eq!(matched(&first), vec!["/a.txt"], "{first:?}");
    assert_eq!(first.get_int("removed_count"), Some(2), "{first:?}");
    let second = page(Some(first.get_text("nextAfterPath").unwrap()));
    assert_eq!(matched(&second), vec!["/z.txt"], "{second:?}");
    assert_eq!(second.get_int("removed_count"), Some(2), "{second:?}");
    assert_eq!(second.get_text("nextAfterPath"), None, "{second:?}");
    fixture.cleanup();
}

/// A marker whose ancestor has since become a non-directory names no entry at
/// this snapshot: it hides and counts nothing, so a listing or glob pages
/// normally instead of refusing `InvalidInput`. The marker check is lenient
/// (`snapshot::find`), not the strict read walk (`snapshot::entry`); reading
/// the marked-but-absent path is `NoSuchPath`.
#[test]
fn a_marker_under_a_replaced_ancestor_hides_nothing_and_pages_normally() {
    let fixture = Fixture::new("t58-marker-replaced", |source| {
        fs::create_dir(source.join("d")).unwrap();
        fs::write(source.join("d/f.txt"), "f\n").unwrap();
        fs::write(source.join("keep.txt"), "k\n").unwrap();
        3
    });
    fixture.fork("work");
    remove(&fixture, "/d/f.txt");

    // Replace `/d` with a regular file: move the directory aside, then write
    // a file over the old name, in one Commit on `work`.
    fixture.apply(
        "work",
        vec![
            SdkValue::map([
                ("op", text("mv")),
                ("from", text("/d")),
                ("to", text("/d2")),
            ]),
            write("/d", "now a file\n"),
        ],
    );

    // The marked path has no entry: a read is absent, not `Removed`.
    let refusal = read(&fixture, "work", "/d/f.txt").expect_err("a marked-but-absent path");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");

    // `list /` pages normally: the marker's parent is `/d`, so it is not a
    // direct hidden child of `/`, and it names no entry to count.
    let listed = fixture.call(
        "file.list",
        vec![("branch", text("work")), ("path", text("/"))],
    );
    let names = paths(&listed);
    assert_eq!(names, vec!["/d", "/d2", "/keep.txt"], "{listed:?}");
    assert_eq!(listed.get_int("removed_count"), Some(0), "{listed:?}");

    // `list /d` reaches a regular file: `NotDirectory`, not the marker's
    // `InvalidInput`.
    let refusal = fixture
        .try_call(
            "file.list",
            vec![("branch", text("work")), ("path", text("/d"))],
        )
        .expect_err("listing a regular file");
    assert_eq!(refusal.code, "NotDirectory", "{refusal:?}");

    // The hidden entry moved with its parent as an absence: the bound view
    // hid `/d/f.txt`, so the renamed `/d2` does not contain it either. The
    // marker now names no live path, so it only matters that list and glob
    // page normally instead of failing `InvalidInput`.
    let refusal = read(&fixture, "work", "/d2/f.txt").expect_err("the moved hidden entry");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");
    let all = glob(&fixture, "/**", "/");
    assert_eq!(matched(&all), vec!["/d", "/d2", "/keep.txt"], "{all:?}");
    assert_eq!(all.get_int("removed_count"), Some(0), "{all:?}");
    fixture.cleanup();
}
