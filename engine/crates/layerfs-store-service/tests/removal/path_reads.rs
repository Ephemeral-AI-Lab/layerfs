//! T5.6: path-aware reads (revision, blame, grep, diff, one-shot edit/cp,
//! rm/mv) and paged list/glob. A hidden path is `Removed` for a read or a
//! cp-from/edit, absent for rm/mv-from, and a visible re-creation for a write,
//! mkdir, cp-to or mv-to; a listing or glob omits it before paging and counts
//! it in one page-independent `removed_count`.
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

fn visible(fixture: &Fixture, branch: &str, path: &str) -> String {
    let value =
        read(fixture, branch, path).unwrap_or_else(|refusal| panic!("{branch}{path}: {refusal:?}"));
    value.get_text("text").unwrap_or_default().to_owned()
}

fn head(fixture: &Fixture, method: &str, fields: Vec<(&str, SdkValue)>) -> String {
    fixture
        .call(method, fields)
        .get_text("head")
        .unwrap()
        .to_owned()
}

fn hidden_frontier(refusal: &SdkRefusal) -> i64 {
    assert_eq!(refusal.code, "Removed", "{refusal:?}");
    let Some(SdkValue::List(hidden)) = refusal.detail.get("paths") else {
        panic!("no paths detail: {:?}", refusal.detail);
    };
    assert_eq!(hidden.len(), 1, "{refusal:?}");
    hidden[0].get_int("frontier_serial").unwrap()
}

#[test]
fn revision_stops_at_a_hidden_version_and_refuses_a_hidden_anchor() {
    let fixture = Fixture::new("t56-revision", |source| {
        fs::write(source.join("a"), "one\ntwo\n").unwrap();
        fs::write(source.join("b"), "b\n").unwrap();
        2
    });
    fixture.fork("work");
    fixture.apply("work", vec![write("/a", "one\nTWO\n")]);
    let second = head(
        &fixture,
        "file.write",
        vec![
            ("branch", text("work")),
            ("path", text("/a")),
            ("content", text("one\nTHREE\n")),
        ],
    );
    remove(&fixture, "/a");

    // The anchor itself is hidden.
    let refusal = fixture
        .try_call(
            "file.history",
            vec![
                ("branch", text("work")),
                ("commit", text(&second)),
                ("path", text("/a")),
            ],
        )
        .expect_err("hidden revision anchor");
    hidden_frontier(&refusal);

    // A visible re-creation above the frontier: the walk stops at the first
    // hidden version instead of skipping past it.
    let third = head(
        &fixture,
        "file.write",
        vec![
            ("branch", text("work")),
            ("path", text("/a")),
            ("content", text("four\n")),
        ],
    );
    let revision = fixture.call(
        "file.history",
        vec![("branch", text("work")), ("path", text("/a"))],
    );
    let found = items(&revision);
    assert_eq!(found.len(), 1, "only the visible re-creation: {revision:?}");
    assert_eq!(found[0].get_text("kind"), Some("Added"));
    assert_eq!(found[0].get("before"), Some(&SdkValue::Null));
    assert_eq!(
        found[0].get("ref").and_then(|r| r.get_text("id")),
        Some(third.as_str())
    );
    fixture.cleanup();
}

#[test]
fn blame_stops_at_a_hidden_version_and_refuses_a_hidden_anchor() {
    let fixture = Fixture::new("t56-blame", |source| {
        fs::write(source.join("a"), "one\ntwo\n").unwrap();
        fs::write(source.join("b"), "b\n").unwrap();
        2
    });
    fixture.fork("work");
    fixture.apply("work", vec![write("/a", "one\nTWO\n")]);
    let second = head(
        &fixture,
        "file.write",
        vec![
            ("branch", text("work")),
            ("path", text("/a")),
            ("content", text("one\nTHREE\n")),
        ],
    );
    remove(&fixture, "/a");

    let refusal = fixture
        .try_call(
            "file.blame",
            vec![
                ("branch", text("work")),
                ("commit", text(&second)),
                ("path", text("/a")),
            ],
        )
        .expect_err("hidden blame anchor");
    hidden_frontier(&refusal);

    let third = head(
        &fixture,
        "file.write",
        vec![
            ("branch", text("work")),
            ("path", text("/a")),
            ("content", text("one\nfour\n")),
        ],
    );
    let blame = fixture.call(
        "file.blame",
        vec![("branch", text("work")), ("path", text("/a"))],
    );
    let Some(SdkValue::List(lines)) = blame.get("lines") else {
        panic!("no blame lines: {blame:?}");
    };
    assert!(!lines.is_empty(), "{blame:?}");
    for line in lines {
        assert_eq!(line.get_text("commit"), Some(third.as_str()), "{blame:?}");
    }
    fixture.cleanup();
}

#[test]
fn grep_omits_hidden_hits_and_refuses_a_hidden_target() {
    let fixture = Fixture::new("t56-grep", |source| {
        fs::write(source.join("a"), "needle one\n").unwrap();
        fs::write(source.join("b"), "needle two\n").unwrap();
        2
    });
    fixture.fork("work");
    remove(&fixture, "/a");

    let refusal = fixture
        .try_call(
            "file.grep",
            vec![
                ("branch", text("work")),
                ("pattern", text("needle")),
                ("path", text("/a")),
            ],
        )
        .expect_err("hidden grep target");
    hidden_frontier(&refusal);

    // A hidden file's hits are omitted, and a paged call does not let them
    // consume the page.
    let page = fixture.call(
        "file.grep",
        vec![
            ("branch", text("work")),
            ("pattern", text("needle")),
            ("path", text("/")),
        ],
    );
    let found = items(&page);
    assert_eq!(found.len(), 1, "{page:?}");
    assert_eq!(found[0].get_text("path"), Some("/b"));
    let paged = fixture.call(
        "file.grep",
        vec![
            ("branch", text("work")),
            ("pattern", text("needle")),
            ("path", text("/")),
            ("pageSize", SdkValue::Int(1)),
        ],
    );
    assert_eq!(items(&paged).len(), 1, "{paged:?}");
    assert_eq!(items(&paged)[0].get_text("path"), Some("/b"));
    assert!(!paged.get_bool("hasMore"), "{paged:?}");

    // A post-frontier re-creation is searched again.
    fixture.call(
        "file.write",
        vec![
            ("branch", text("work")),
            ("path", text("/a")),
            ("content", text("needle again\n")),
        ],
    );
    let again = fixture.call(
        "file.grep",
        vec![
            ("branch", text("work")),
            ("pattern", text("needle")),
            ("path", text("/")),
        ],
    );
    assert_eq!(items(&again).len(), 2, "{again:?}");
    fixture.cleanup();
}

#[test]
fn grep_resume_filters_a_hidden_folder_and_an_exact_file_across_the_index_threshold() {
    let fixture = Fixture::new("grep-hidden-resume", |source| {
        for (dir, count) in [("d/a", 5), ("d/b", 4)] {
            fs::create_dir_all(source.join(dir)).unwrap();
            for i in 0..count {
                fs::write(source.join(format!("{dir}/{i}")), "hit\n").unwrap();
            }
        }
        12
    });
    remove(&fixture, "/d/a");
    remove(&fixture, "/d/b/2");

    // Counting /d first, the exact marker is question 9, 8 or 7 depending
    // on how many files the cursor passed inside the hidden folder.
    for after in [None, Some("/d/a/0"), Some("/d/a/1")] {
        let mut args = vec![
            ("branch", text("main")),
            ("path", text("/d")),
            ("pattern", text("hit")),
        ];
        if let Some(path) = after {
            args.push(("afterPath", text(path)));
            args.push(("afterDone", SdkValue::Bool(true)));
        }
        let page = fixture.call("file.grep", args);
        assert_eq!(paths(&page), ["/d/b/0", "/d/b/1", "/d/b/3"], "{after:?}");
    }
    fixture.cleanup();
}

#[test]
fn one_shot_edit_and_cp_from_a_hidden_path_refuse_removed() {
    let fixture = Fixture::new("t56-one-shot", |source| {
        fs::write(source.join("a"), "a\n").unwrap();
        fs::write(source.join("b"), "b\n").unwrap();
        fs::create_dir(source.join("d")).unwrap();
        fs::write(source.join("d/f"), "f\n").unwrap();
        4
    });
    for branch in ["rm", "mvfrom", "cpfrom", "edit", "cpto"] {
        fixture.fork(branch);
    }
    remove(&fixture, "/a");

    // edit and cp-from are `Removed`, not `NoSuchPath`.
    let refusal = fixture
        .try_call(
            "file.edit",
            vec![
                ("branch", text("edit")),
                ("path", text("/a")),
                ("oldText", text("a")),
                ("newText", text("z")),
            ],
        )
        .expect_err("hidden edit");
    hidden_frontier(&refusal);
    let refusal = fixture
        .try_call(
            "file.cp",
            vec![
                ("branch", text("cpfrom")),
                ("from", text("/a")),
                ("to", text("/copy")),
            ],
        )
        .expect_err("hidden cp source");
    hidden_frontier(&refusal);

    // rm and mv-from treat it as absent (the tree has no entry there).
    let refusal = fixture
        .try_call(
            "file.rm",
            vec![("branch", text("rm")), ("path", text("/a"))],
        )
        .expect_err("hidden rm");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");
    let refusal = fixture
        .try_call(
            "file.mv",
            vec![
                ("branch", text("mvfrom")),
                ("from", text("/a")),
                ("to", text("/moved")),
            ],
        )
        .expect_err("hidden mv source");
    assert_eq!(refusal.code, "NoSuchPath", "{refusal:?}");

    // A never-existing path stays NoSuchPath for edit and rm.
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
    assert_eq!(refusal.code, "NoSuchPath", "edit: {refusal:?}");
    let refusal = fixture
        .try_call(
            "file.rm",
            vec![("branch", text("rm")), ("path", text("/missing"))],
        )
        .expect_err("absent rm");
    assert_eq!(refusal.code, "NoSuchPath", "rm: {refusal:?}");

    // cp-to a hidden path is a visible re-creation.
    fixture.call(
        "file.cp",
        vec![
            ("branch", text("cpto")),
            ("from", text("/b")),
            ("to", text("/a")),
        ],
    );
    assert_eq!(visible(&fixture, "cpto", "/a"), "b\n");
    assert_eq!(visible(&fixture, "cpto", "/b"), "b\n");
    fixture.cleanup();
}

#[test]
fn paged_list_and_glob_skip_hidden_entries_before_paging() {
    let fixture = Fixture::new("t56-paged", |source| {
        fs::write(source.join("a"), "a\n").unwrap();
        fs::write(source.join("b"), "b\n").unwrap();
        fs::write(source.join("c"), "c\n").unwrap();
        fs::create_dir(source.join("d")).unwrap();
        fs::write(source.join("d/f"), "f\n").unwrap();
        5
    });
    fixture.fork("work");
    remove(&fixture, "/a");
    remove(&fixture, "/d");

    // A non-paged listing omits the hidden entries and counts both.
    let listed = fixture.call(
        "file.list",
        vec![("branch", text("work")), ("path", text("/"))],
    );
    assert_eq!(paths(&listed), vec!["/b", "/c"], "{listed:?}");
    assert_eq!(listed.get_int("removed_count"), Some(2));

    // Each page skips hidden entries before its page slot and reports the
    // same page-independent removed_count.
    let first = fixture.call(
        "file.list",
        vec![
            ("branch", text("work")),
            ("path", text("/")),
            ("pageSize", SdkValue::Int(1)),
        ],
    );
    assert_eq!(paths(&first), vec!["/b"], "{first:?}");
    assert_eq!(first.get_int("removed_count"), Some(2));
    assert_eq!(first.get_text("nextAfterName"), Some("b"), "{first:?}");
    let second = fixture.call(
        "file.list",
        vec![
            ("branch", text("work")),
            ("path", text("/")),
            ("afterName", text("b")),
            ("pageSize", SdkValue::Int(1)),
        ],
    );
    assert_eq!(paths(&second), vec!["/c"], "{second:?}");
    assert_eq!(second.get_int("removed_count"), Some(2));
    assert!(!second.get_bool("hasMore"), "{second:?}");

    // A legacy numeric page also counts only visible matches.
    let legacy = fixture.call(
        "file.list",
        vec![
            ("branch", text("work")),
            ("path", text("/")),
            ("pageSize", SdkValue::Int(1)),
            ("pagePos", SdkValue::Int(1)),
        ],
    );
    assert_eq!(paths(&legacy), vec!["/c"], "{legacy:?}");

    // A glob omits hidden matches and counts them on every page.
    let globbed = fixture.call(
        "file.glob",
        vec![
            ("branch", text("work")),
            ("pattern", text("/*")),
            ("path", text("/")),
        ],
    );
    let matched: Vec<&str> = match globbed.get("items") {
        Some(SdkValue::List(items)) => items
            .iter()
            .filter_map(|item| item.get_text("path"))
            .collect(),
        other => panic!("no glob items: {other:?}"),
    };
    assert_eq!(matched, vec!["/b", "/c"], "{globbed:?}");
    assert_eq!(globbed.get_int("removed_count"), Some(2));

    let glob_first = fixture.call(
        "file.glob",
        vec![
            ("branch", text("work")),
            ("pattern", text("/*")),
            ("path", text("/")),
            ("pageSize", SdkValue::Int(1)),
        ],
    );
    assert_eq!(paths(&glob_first), vec!["/b"], "{glob_first:?}");
    assert_eq!(glob_first.get_int("removed_count"), Some(2));
    assert_eq!(
        glob_first.get_text("nextAfterPath"),
        Some("/b"),
        "{glob_first:?}"
    );
    let glob_second = fixture.call(
        "file.glob",
        vec![
            ("branch", text("work")),
            ("pattern", text("/*")),
            ("path", text("/")),
            ("afterPath", text("/b")),
            ("pageSize", SdkValue::Int(1)),
        ],
    );
    assert_eq!(paths(&glob_second), vec!["/c"], "{glob_second:?}");
    assert_eq!(glob_second.get_int("removed_count"), Some(2));
    assert!(!glob_second.get_bool("hasMore"), "{glob_second:?}");
    fixture.cleanup();
}

#[test]
fn list_counts_existing_direct_hidden_children_across_windows() {
    // Long names spread these bindings across multiple directory leaves.
    let suffix = "x".repeat(160);
    let hidden_name = |index| format!("hidden-{index:02}-{suffix}");
    let fixture = Fixture::new("list-hidden-windows", |source| {
        for directory in ["listed", "listed/nested", "listed-other"] {
            fs::create_dir(source.join(directory)).unwrap();
        }
        for index in 0..65 {
            fs::write(source.join("listed").join(hidden_name(index)), "").unwrap();
        }
        for file in ["listed/visible", "listed/nested/file", "listed-other/file"] {
            fs::write(source.join(file), "").unwrap();
        }
        71
    });
    fixture.fork("work");
    for index in 0..65 {
        remove(&fixture, &format!("/listed/{}", hidden_name(index)));
    }
    for path in [
        "/listed/missing",
        "/listed/nested/file",
        "/listed-other/file",
    ] {
        remove(&fixture, path);
    }

    let list = |pagination: Option<(&str, SdkValue)>| {
        let mut fields = vec![
            ("branch", text("work")),
            ("path", text("/listed")),
            ("pageSize", SdkValue::Int(1)),
        ];
        if let Some(extra) = pagination {
            fields.push(extra);
        }
        fixture.call("file.list", fields)
    };
    for (answer, expected) in [
        (list(None), "/listed/nested"),
        (list(Some(("pagePos", SdkValue::Int(1)))), "/listed/visible"),
        (list(Some(("afterName", text("nested")))), "/listed/visible"),
    ] {
        assert_eq!(paths(&answer), vec![expected], "{answer:?}");
        assert_eq!(answer.get_int("removed_count"), Some(65));
    }

    fixture.apply(
        "work",
        vec![
            write(&format!("/listed/{}", hidden_name(0)), "recreated"),
            write(&format!("/listed/{}", hidden_name(64)), "recreated"),
        ],
    );
    remove(&fixture, &format!("/listed/{}", hidden_name(64)));
    let later = list(None);
    assert_eq!(
        paths(&later),
        vec![format!("/listed/{}", hidden_name(0))],
        "{later:?}"
    );
    assert_eq!(later.get_int("removed_count"), Some(1));
    fixture.cleanup();
}

/// The hidden count of a listing reads the listed directory's bindings, not
/// the hidden children's inodes (#287 E2): `/a` and `/b` hold the same 1,000
/// files and every tenth of `/a` is hidden. The hidden names sit in every
/// one of `/a`'s directory leaves and, ten serials apart, in every inode leaf
/// that holds `/a`'s files, so reading their inodes would cost one more
/// object per inode leaf (at least 10, for leaves of at most 100 rows).
/// Listing `/b` first leaves the shared upper pages to `/a`, so the extra
/// objects of `/a`'s page are its directory leaves at most.
///
/// Measured: 1 extra object here; the inode reads it replaced cost 21.
#[test]
fn list_hidden_count_reads_bindings_not_hidden_inodes() {
    let fixture = Fixture::new("list-hidden-bindings", |source| {
        for directory in ["a", "b"] {
            fs::create_dir(source.join(directory)).unwrap();
            for index in 0..1000 {
                fs::write(source.join(directory).join(format!("f{index:04}")), "").unwrap();
            }
        }
        2002
    });
    fixture.fork("work");
    for index in (9..1000).step_by(10) {
        remove(&fixture, &format!("/a/f{index:04}"));
    }
    let list = |path: &str| {
        let before = fixture.work();
        let answer = fixture.call(
            "file.list",
            vec![
                ("branch", text("work")),
                ("path", text(path)),
                ("pageSize", SdkValue::Int(5)),
            ],
        );
        (answer, fixture.since(before))
    };
    let (plain, plain_work) = list("/b");
    let (hidden, hidden_work) = list("/a");
    assert_eq!(plain.get_int("removed_count"), Some(0));
    assert_eq!(hidden.get_int("removed_count"), Some(100));
    assert_eq!(
        paths(&hidden),
        ["/a/f0000", "/a/f0001", "/a/f0002", "/a/f0003", "/a/f0004"]
    );
    // Below one inode leaf's read per ten hidden children.
    const EXTRA_OBJECTS: u64 = 4;
    let extra = hidden_work.object_ids.saturating_sub(plain_work.object_ids);
    assert!(
        extra <= EXTRA_OBJECTS,
        "the hidden count read {extra} objects beyond the plain listing: plain={plain_work:?} hidden={hidden_work:?}"
    );
    fixture.cleanup();
}

#[test]
fn commit_diff_treats_a_hidden_side_as_absent_in_both_directions() {
    let fixture = Fixture::new("t56-branch-diff", |source| {
        fs::write(source.join("a"), "a\n").unwrap();
        fs::write(source.join("b"), "b\n").unwrap();
        2
    });
    fixture.fork("left");
    fixture.fork("right");
    remove(&fixture, "/a");
    // `right` re-creates /a above the frontier; `left` stays at the hidden base.
    fixture.call(
        "file.write",
        vec![
            ("branch", text("right")),
            ("path", text("/a")),
            ("content", text("new\n")),
        ],
    );

    let change_of = |value: &SdkValue| -> Option<String> {
        let Some(SdkValue::List(items)) = value.get("items") else {
            return None;
        };
        items
            .iter()
            .find(|item| item.get_text("path") == Some("/a"))
            .and_then(|item| item.get_text("change"))
            .map(str::to_owned)
    };

    // A hidden `from` side is an addition, not a spurious modification or
    // removal.
    let forward = fixture.call(
        "commit.diff",
        vec![("ref", text("right")), ("from", text("left"))],
    );
    assert_eq!(change_of(&forward).as_deref(), Some("added"), "{forward:?}");

    // The reverse direction lists the same path as removed.
    let reverse = fixture.call(
        "commit.diff",
        vec![("ref", text("left")), ("from", text("right"))],
    );
    assert_eq!(
        change_of(&reverse).as_deref(),
        Some("removed"),
        "{reverse:?}"
    );
    fixture.cleanup();
}
