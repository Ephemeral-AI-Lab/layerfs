//! The same two sides merged twice, each into its own new Branch, give the
//! same files. A Branch merge stamps the files it changes in the destination
//! with its own time (warm builds: a merged source must look newer than
//! output built before the merge), so the two roots differ in those times
//! alone. `commit.diff` between the two results lists those paths as
//! `mtime` (content, mode, kind and inode equal), never as `modified`
//! files; Quarry v3 read every merged path as modified there.
use crate::support;

use layerfs_protocol::sdk::SdkValue;
use std::collections::BTreeSet;
use std::fs;
use support::{items, write, Fixture};

fn tree(source: &std::path::Path) -> usize {
    for dir in ["src", "tests"] {
        fs::create_dir(source.join(dir)).unwrap();
        for index in 0..3 {
            fs::write(
                source.join(format!("{dir}/f{index}.rs")),
                format!("{dir} {index}\n"),
            )
            .unwrap();
        }
    }
    fs::write(source.join("README"), "readme\n").unwrap();
    // two directories, six files and README
    9
}

fn merge(fixture: &Fixture, into: &str) -> SdkValue {
    let merged = fixture.call(
        "branch.merge",
        vec![
            ("branch", SdkValue::text("task")),
            ("with", SdkValue::text("upstream")),
            ("name", SdkValue::text(into)),
        ],
    );
    assert_eq!(merged.get_text("kind"), Some("Merged"), "{merged:?}");
    merged
}

/// Every row of `commit.diff` from `from` to `to`, in one page.
fn diff(fixture: &Fixture, from: &str, to: &str) -> Vec<SdkValue> {
    let page = fixture.call(
        "commit.diff",
        vec![
            ("ref", SdkValue::text(to)),
            ("from", SdkValue::text(from)),
            ("limit", SdkValue::Int(1000)),
        ],
    );
    assert!(matches!(page.get("next"), None | Some(SdkValue::Null)));
    items(&page).to_vec()
}

#[test]
fn a_merge_done_twice_differs_only_in_its_times() {
    let fixture = Fixture::new("sdk-merge-twice", tree);
    fixture.fork("task");
    fixture.fork("upstream");
    fixture.apply("task", vec![write("/src/f0.rs", "task edit\n")]);
    // what the merge brings into `task`: an edit, a new file, a new folder
    let brought = ["/src/f1.rs", "/tests/new.rs", "/docs", "/docs/a.md"];
    fixture.apply(
        "upstream",
        vec![
            write("/src/f1.rs", "upstream edit\n"),
            write("/tests/new.rs", "new test\n"),
            write("/docs/a.md", "docs\n"),
        ],
    );
    let first = merge(&fixture, "merged-1");
    let second = merge(&fixture, "merged-2");

    // Against the destination, what the merge brought is a real change.
    let from_task = diff(&fixture, "task", "merged-1");
    let modified = from_task
        .iter()
        .find(|row| row.get_text("path") == Some("/src/f1.rs"))
        .unwrap_or_else(|| panic!("/src/f1.rs not listed: {from_task:?}"));
    assert_eq!(modified.get_text("change"), Some("modified"));
    assert!(modified.get_bool("content"));

    // Between the two results: the same files, times aside.
    let rows = diff(&fixture, "merged-1", "merged-2");
    let same_root = first.get_text("root") == second.get_text("root");
    assert_eq!(rows.is_empty(), same_root, "{rows:?}");
    let allowed: BTreeSet<&str> = brought.into_iter().collect();
    for row in &rows {
        let path = row.get_text("path").unwrap();
        assert!(allowed.contains(path), "{path} differs: {rows:?}");
        assert_eq!(row.get_text("change"), Some("mtime"), "{row:?}");
        assert!(!row.get_bool("content"), "{row:?}");
        assert!(!row.get_bool("identity"), "{row:?}");
        assert!(row.get_bool("metadata"), "{row:?}");
        assert_eq!(
            row.get("metadataFields"),
            Some(&SdkValue::List(vec![SdkValue::text("mtime")])),
            "{row:?}"
        );
    }
    fixture.cleanup();
}
