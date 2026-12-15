//! A changed regular file whose lines a `commit.diff` page does not show
//! says why (shop run, 2026-12-11: "no text diff" for a modified
//! lockfile): `noText` `binary` or `too_large`, else `hunksOmitted` when its
//! lines did not fit; a page narrowed by `path` has the larger budget, so a
//! lockfile past 48 KiB of lines fits alone.
use crate::support;

use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::filesystem::compare::diff::SCOPED_REPLY_BUDGET;
use std::fmt::Write as _;
use support::{items, write, Fixture};

/// Lines of about 40 bytes: 1,400 of them cost about 90 KiB with the
/// per-line charge, past 48 KiB and within the scoped budget.
fn text(round: usize) -> String {
    (0..1400).fold(String::new(), |mut out, line| {
        let mark = if line == 700 { round } else { 0 };
        let _ = writeln!(out, "    \"line {line:04}\": \"value {mark}\",");
        out
    })
}

fn diff(fixture: &Fixture, path: Option<&str>) -> SdkValue {
    let mut fields = vec![
        ("ref", SdkValue::text("work")),
        ("hunks", SdkValue::Bool(true)),
    ];
    if let Some(path) = path {
        fields.push(("path", SdkValue::text(path)));
    }
    fixture.call("commit.diff", fields)
}

fn row<'a>(page: &'a SdkValue, path: &str) -> &'a SdkValue {
    items(page)
        .iter()
        .find(|item| item.get_text("path") == Some(path))
        .unwrap_or_else(|| panic!("{path} not listed: {page:?}"))
}

#[test]
fn a_file_without_lines_says_why_and_one_path_has_the_larger_budget() {
    let fixture = Fixture::new("sdk-diff-no-text", |source| {
        std::fs::write(source.join("lock.json"), text(0)).unwrap();
        std::fs::write(source.join("logo.bin"), b"\0one").unwrap();
        std::fs::write(source.join("big.txt"), "x\n".repeat(600 * 1024)).unwrap();
        std::fs::write(source.join("small.txt"), "one\n").unwrap();
        4
    });
    fixture.fork("work");
    fixture.apply(
        "work",
        vec![
            write("/lock.json", text(1)),
            write("/logo.bin", b"\0two".to_vec()),
            write("/big.txt", "x\n".repeat(600 * 1024 + 1)),
            write("/small.txt", "two\n"),
        ],
    );
    let page = diff(&fixture, None);
    assert_eq!(row(&page, "/big.txt").get_text("noText"), Some("too_large"));
    assert_eq!(row(&page, "/logo.bin").get_text("noText"), Some("binary"));
    let lock = row(&page, "/lock.json");
    assert!(lock.get_bool("hunksOmitted"), "{lock:?}");
    assert_eq!(lock.get("hunks"), Some(&SdkValue::Null));
    assert_eq!(lock.get("noText"), None);
    let small = row(&page, "/small.txt");
    assert!(matches!(small.get("hunks"), Some(SdkValue::List(_))));
    assert_eq!(small.get("noText"), None);

    // alone: the lockfile's lines fit the scoped budget
    let alone = diff(&fixture, Some("/lock.json"));
    let lock = row(&alone, "/lock.json");
    assert!(!lock.get_bool("hunksOmitted"), "{lock:?}");
    let Some(SdkValue::List(lines)) = lock.get("hunks") else {
        panic!("{lock:?}")
    };
    let cost: usize = (lines.iter())
        .map(|line| line.get_text("text").unwrap().len() + 24)
        .sum();
    assert!(cost > 48 * 1024 && cost <= SCOPED_REPLY_BUDGET, "{cost}");
    let changed: Vec<_> = (lines.iter())
        .filter(|line| line.get_text("op") != Some(" "))
        .map(|line| (line.get_text("op").unwrap(), line.get_text("text").unwrap()))
        .collect();
    assert_eq!(
        changed,
        [
            ("-", "    \"line 0700\": \"value 0\","),
            ("+", "    \"line 0700\": \"value 1\","),
        ]
    );
    // still binary and too large alone
    let big = diff(&fixture, Some("/big.txt"));
    assert_eq!(row(&big, "/big.txt").get_text("noText"), Some("too_large"));
    fixture.cleanup();
}
