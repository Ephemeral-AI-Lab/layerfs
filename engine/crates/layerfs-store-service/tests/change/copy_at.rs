//! `file.cp` with `at`: a path copied as another Branch or Commit holds
//! it, byte for byte, a folder with everything in it; `overwrite` replaces
//! what the destination holds. The reference is resolved to one Commit,
//! refused as `commit.diff` refuses its references, and a path it does not
//! hold is `NoSuchPath` naming it.
use crate::support::Fixture;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
#[cfg(unix)]
use std::fmt::Write as _;
use std::fs;

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

#[cfg(unix)]
/// Lines enough to pass the chunking cutoff and several read windows.
fn big() -> String {
    (0..6000).fold(String::new(), |mut out, n| {
        let _ = writeln!(out, "line {n}: {}", "abcdefghij".repeat(n % 7 + 1));
        out
    })
}

/// Bytes that are no text: a NUL and every byte value, repeated.
fn binary() -> Vec<u8> {
    (0..300_000u32).map(|n| (n * 7 % 256) as u8).collect()
}

fn copy(
    fixture: &Fixture,
    from: &str,
    to: &str,
    extra: &[(&str, SdkValue)],
) -> Result<SdkValue, SdkRefusal> {
    let mut fields = vec![("branch", t("feat")), ("from", t(from)), ("to", t(to))];
    fields.extend(extra.iter().cloned());
    fixture.try_call("file.cp", fields)
}

fn write(fixture: &Fixture, path: &str, bytes: &[u8]) -> SdkValue {
    let fields = vec![
        ("branch", t("feat")),
        ("path", t(path)),
        ("bytes", SdkValue::Bytes(bytes.to_vec())),
    ];
    fixture.call("file.write", fields)
}

/// The paths whose bytes, kind or presence differ between Branch feat and
/// `from` under `path`; a changed time, inode or folder listing alone is no
/// difference here.
fn differing(fixture: &Fixture, from: &str, path: &str) -> Vec<String> {
    let diff = fixture.call(
        "commit.diff",
        vec![("ref", t("feat")), ("from", t(from)), ("path", t(path))],
    );
    let Some(SdkValue::List(items)) = diff.get("items") else {
        panic!("no items: {diff:?}");
    };
    (items.iter())
        .filter(|item| match item.get_text("change") {
            // a copy is stamped with its own time, and may get a new inode:
            // the same bytes either way
            Some("mtime" | "identity") => false,
            Some("modified") => {
                item.get_text("type") != Some("dir")
                    && item.get("content") != Some(&SdkValue::Bool(false))
            }
            _ => true,
        })
        .map(|item| item.get_text("path").unwrap_or_default().to_owned())
        .collect()
}

fn text(fixture: &Fixture, path: &str) -> String {
    let mut text = String::new();
    let mut line = 1;
    loop {
        let read = fixture.call(
            "file.read",
            vec![
                ("branch", t("feat")),
                ("path", t(path)),
                ("startLine", SdkValue::Int(line)),
            ],
        );
        text.push_str(read.get_text("text").expect("text"));
        match read.get_int("nextLine") {
            Some(next) => line = next,
            None => return text,
        }
    }
}

#[cfg(unix)]
#[test]
fn a_copy_from_main_takes_its_bytes_and_folders() {
    let fixture = Fixture::new("copy-at", |source| {
        fs::write(source.join("big.txt"), big()).unwrap();
        fs::write(source.join("data.bin"), binary()).unwrap();
        fs::create_dir_all(source.join("dir/deep")).unwrap();
        fs::write(source.join("dir/deep/f.txt"), b"f\n").unwrap();
        fs::write(source.join("dir/g.txt"), b"g\n").unwrap();
        std::os::unix::fs::symlink("g.txt", source.join("dir/link")).unwrap();
        7
    });
    fixture.fork("feat");
    let mine = big().replace("line 7:", "LINE SEVEN:");
    write(&fixture, "/big.txt", mine.as_bytes());
    write(&fixture, "/data.bin", b"\0mine");
    // an existing path is refused unless overwritten
    let held = copy(&fixture, "/big.txt", "/big.txt", &[("at", t("main"))]).unwrap_err();
    assert_eq!(held.code, "Exists", "{held:?}");
    let over = [("at", t("main")), ("overwrite", SdkValue::Bool(true))];
    let taken = copy(&fixture, "/big.txt", "/big.txt", &over).unwrap();
    assert_eq!(taken.get_text("kind"), Some("Committed"), "{taken:?}");
    assert_eq!(text(&fixture, "/big.txt"), big());
    copy(&fixture, "/data.bin", "/data.bin", &over).unwrap();
    assert!(differing(&fixture, "main", "/data.bin").is_empty());
    // to a new path, a folder with everything in it, its link a link
    copy(&fixture, "/data.bin", "/copy.bin", &over[..1]).unwrap();
    copy(&fixture, "/dir", "/again", &over[..1]).unwrap();
    let link = fixture.call(
        "file.stat",
        vec![("branch", t("feat")), ("path", t("/again/link"))],
    );
    assert_eq!(link.get_text("type"), Some("symlink"), "{link:?}");
    assert_eq!(text(&fixture, "/again/deep/f.txt"), "f\n");
    // a folder onto a folder replaces it: a file only the Branch had goes
    write(&fixture, "/dir/only-mine.txt", b"x");
    write(&fixture, "/dir/g.txt", b"changed\n");
    copy(&fixture, "/dir", "/dir", &over).unwrap();
    assert!(differing(&fixture, "main", "/dir").is_empty());
    // copying what the Branch already holds commits nothing
    let same = copy(&fixture, "/big.txt", "/big.txt", &over).unwrap();
    assert_eq!(same.get_text("kind"), Some("UpToDate"), "{same:?}");
    fixture.cleanup();
}

#[test]
fn committed_copy_preserves_empty_files_links_and_window_edges() {
    let fixture = Fixture::new("copy-at-edges", |source| {
        let dir = source.join("dir");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("empty"), b"").unwrap();
        fs::write(dir.join("one"), b"a").unwrap();
        fs::hard_link(dir.join("one"), dir.join("alias")).unwrap();
        let bytes = binary();
        for len in [131_071, 131_072, 131_073] {
            fs::write(dir.join(len.to_string()), &bytes[..len]).unwrap();
        }
        7
    });
    fixture.fork("feat");
    let over = [("at", t("main")), ("overwrite", SdkValue::Bool(true))];
    write(&fixture, "/dir/empty", b"old");
    copy(&fixture, "/dir", "/dir", &over).unwrap();
    assert!(differing(&fixture, "main", "/dir").is_empty());
    write(&fixture, "/dir/alias", b"changed");
    assert_eq!(text(&fixture, "/dir/one"), "changed");
    copy(&fixture, "/dir/one", "/dir/alias", &over).unwrap();
    assert_eq!(text(&fixture, "/dir/one"), "a");
    copy(&fixture, "/dir/empty", "/dir/one", &over).unwrap();
    assert_eq!(text(&fixture, "/dir/alias"), "");
    fixture.cleanup();
}

#[test]
fn committed_copy_checks_the_source_before_replacing_its_prefix() {
    let fixture = Fixture::new("copy-at-prefix", |source| {
        fs::create_dir_all(source.join("original/hide")).unwrap();
        fs::write(source.join("original/hide/file"), "hidden").unwrap();
        fs::create_dir_all(source.join("original/hide-too")).unwrap();
        fs::write(source.join("original/hide-too/f"), "visible").unwrap();
        5
    });
    fixture.fork("feat");
    fixture.call("project.hide_path", vec![("path", t("/original/hide"))]);
    let at = [("at", t("main"))];
    copy(&fixture, "/original", "/x", &at).unwrap();
    let long = format!("/{}", "a".repeat(255));
    copy(&fixture, "/", &long, &at).unwrap();
    for prefix in ["/x".into(), format!("{long}/original")] {
        assert_eq!(text(&fixture, &format!("{prefix}/hide-too/f")), "visible");
        let hidden = fixture
            .try_call(
                "file.stat",
                vec![
                    ("branch", t("feat")),
                    ("path", t(&format!("{prefix}/hide"))),
                ],
            )
            .unwrap_err();
        assert_eq!(hidden.code, "NoSuchPath", "{hidden:?}");
    }
    fixture.cleanup();
}

#[test]
fn a_copy_reads_one_commit_and_names_what_it_cannot_find() {
    let fixture = Fixture::new("copy-at-refused", |source| {
        fs::write(source.join("a.txt"), b"main\n").unwrap();
        1
    });
    fixture.fork("feat");
    fixture.fork("other");
    let theirs = fixture.call(
        "file.write",
        vec![
            ("branch", t("other")),
            ("path", t("/a.txt")),
            ("content", t("theirs\n")),
        ],
    );
    let id = theirs.get_text("head").unwrap().to_owned();
    // a Branch, and a Commit by a prefix
    let over = ("overwrite", SdkValue::Bool(true));
    copy(
        &fixture,
        "/a.txt",
        "/a.txt",
        &[("at", t("other")), over.clone()],
    )
    .unwrap();
    assert_eq!(text(&fixture, "/a.txt"), "theirs\n");
    copy(&fixture, "/a.txt", "/b.txt", &[("at", t(&id[..12]))]).unwrap();
    assert_eq!(text(&fixture, "/b.txt"), "theirs\n");
    // an unknown reference, a path the reference does not hold
    let branch = copy(&fixture, "/a.txt", "/c.txt", &[("at", t("nosuch"))]).unwrap_err();
    assert_eq!(branch.code, "NoSuchBranch", "{branch:?}");
    let commit = copy(&fixture, "/a.txt", "/c.txt", &[("at", t("deadbeef00"))]).unwrap_err();
    assert_eq!(commit.code, "NoSuchCommit", "{commit:?}");
    let missing = copy(&fixture, "/b.txt", "/c.txt", &[("at", t("main"))]).unwrap_err();
    assert_eq!(missing.code, "NoSuchPath", "{missing:?}");
    assert!(
        missing
            .message
            .starts_with("/b.txt does not exist at main@"),
        "{missing:?}"
    );
    // the guard covers the destination: another writer changed it
    let since = copy(&fixture, "/a.txt", "/d.txt", &[("at", t("main"))]).unwrap();
    let since = since.get_text("head").unwrap().to_owned();
    write(&fixture, "/d.txt", b"moved on\n");
    let guarded = [
        ("at", t("main")),
        over.clone(),
        ("unchangedSince", t(&since)),
    ];
    let refused = copy(&fixture, "/a.txt", "/d.txt", &guarded).unwrap_err();
    assert_eq!(refused.code, "Conflict", "{refused:?}");
    assert_eq!(refused.detail.get_text("reason"), Some("changed"));
    // a path only read at the reference is not guarded
    copy(&fixture, "/a.txt", "/e.txt", &guarded).unwrap();
    // in a change list too, with its index named
    let changes = SdkValue::List(vec![SdkValue::map([
        ("op", t("cp")),
        ("from", t("/gone.txt")),
        ("to", t("/f.txt")),
        ("at", t("main")),
    ])]);
    let listed = fixture
        .try_call(
            "file.apply",
            vec![("branch", t("feat")), ("changes", changes)],
        )
        .unwrap_err();
    assert_eq!(listed.code, "NoSuchPath", "{listed:?}");
    assert_eq!(listed.detail.get_int("index"), Some(0));
    fixture.cleanup();
}

#[test]
fn overwrite_within_the_branch_replaces_the_destination() {
    let fixture = Fixture::new("copy-overwrite", |source| {
        fs::create_dir_all(source.join("dir")).unwrap();
        fs::write(source.join("dir/a.txt"), b"a\n").unwrap();
        fs::write(source.join("b.txt"), b"b\n").unwrap();
        3
    });
    fixture.fork("feat");
    let over = [("overwrite", SdkValue::Bool(true))];
    let held = copy(&fixture, "/b.txt", "/dir/a.txt", &[]).unwrap_err();
    assert_eq!(held.code, "Exists", "{held:?}");
    copy(&fixture, "/b.txt", "/dir/a.txt", &over).unwrap();
    assert_eq!(text(&fixture, "/dir/a.txt"), "b\n");
    // a file onto a folder replaces the folder
    copy(&fixture, "/b.txt", "/dir", &over).unwrap();
    assert_eq!(text(&fixture, "/dir"), "b\n");
    // a copy may not replace a folder that holds its source
    fixture.call(
        "file.mkdir",
        vec![("branch", t("feat")), ("path", t("/up"))],
    );
    write(&fixture, "/up/c.txt", b"c\n");
    let within = copy(&fixture, "/up/c.txt", "/up", &over).unwrap_err();
    assert_eq!(within.code, "InvalidInput", "{within:?}");
    assert_eq!(within.message, "source and destination overlap");
    fixture.cleanup();
}
