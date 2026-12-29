//! `file.grep`, `file.list` and `file.glob` charge each item as it is
//! answered, with the cursor it would end the page with: names of U+0001
//! answer as six JSON bytes each. A page that says more always has an item
//! and a cursor to continue from, and an item whose page cannot fit the
//! reply budget even alone is refused by name.
use crate::support;

use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use support::Fixture;

const FILES: usize = 8;

fn t(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// `count` folders deep, each name `length` U+0001 characters.
fn deep(count: usize, length: usize) -> String {
    format!("/{}", "\u{1}".repeat(length)).repeat(count)
}

fn name(n: usize) -> String {
    format!("{}{n}.txt", "\u{1}".repeat(195))
}

/// Branch `work` with [`FILES`] files in a folder of five 250-character
/// names (paths of 1,456 bytes, about 8.7 KiB answered) and one file in a
/// folder of fifteen 253-character names with a 255-character name (4,066
/// bytes, about 24 KiB answered).
fn escaped(label: &str) -> (Fixture, String, String) {
    let fixture = Fixture::new(label, |source| {
        std::fs::write(source.join("seed.txt"), "seed\n").unwrap();
        1
    });
    fixture.fork("work");
    let (shallow, long) = (deep(5, 250), deep(15, 253));
    let line = format!("needle {}\n", "\u{1}".repeat(1_000));
    let mut paths: Vec<String> = (0..FILES)
        .map(|n| format!("{shallow}/{}", name(n)))
        .collect();
    paths.push(format!("{long}/{}", "\u{1}".repeat(255)));
    for path in paths {
        fixture.call(
            "file.write",
            vec![
                ("branch", t("work")),
                ("path", t(&path)),
                ("content", t(&line)),
            ],
        );
    }
    (fixture, shallow, long)
}

/// Every page of `method` from `request` through its cursor alone, at the
/// largest page size: each page that says more has items and a cursor.
/// Returns the items and the number of pages.
fn pages(
    fixture: &Fixture,
    method: &str,
    request: &[(&str, SdkValue)],
    cursor: impl Fn(&SdkValue) -> Vec<(&'static str, SdkValue)>,
) -> (Vec<SdkValue>, usize) {
    let (mut items, mut next) = (Vec::new(), Vec::new());
    for pages in 1..=4 * FILES {
        let mut args = request.to_vec();
        args.push(("pageSize", SdkValue::Int(1000)));
        args.extend(next.iter().cloned());
        let page = fixture.call(method, args);
        let Some(SdkValue::List(found)) = page.get("items") else {
            panic!("{method} answers items: {page:?}");
        };
        let key = match method {
            "file.list" => Some(("nextAfterName", "name")),
            "file.glob" => Some(("nextAfterPath", "path")),
            _ => None,
        };
        if let Some((cursor, field)) = key {
            let expected = if page.get_bool("hasMore") {
                found.last().unwrap().get(field).unwrap()
            } else {
                &SdkValue::Null
            };
            assert_eq!(page.get(cursor), Some(expected), "{method} page {pages}");
        }
        items.extend(found.iter().cloned());
        if !page.get_bool("hasMore") {
            return (items, pages);
        }
        assert!(!found.is_empty(), "{method} says more with no item");
        next = cursor(&page);
        assert!(!next.is_empty(), "{method} says more with no cursor");
    }
    panic!("{method} did not finish");
}

fn refused(fixture: &Fixture, method: &str, request: Vec<(&str, SdkValue)>, item: &str) {
    let refusal: SdkRefusal = fixture
        .try_call(method, request)
        .expect_err("an item that cannot fit alone is refused");
    assert_eq!(refusal.code, "Capacity", "{refusal:?}");
    assert!(refusal.message.contains("alone needs"), "{refusal:?}");
    assert_eq!(refusal.detail.get_text("item"), Some(item));
}

#[test]
fn grep_pages_charge_escaped_paths_and_refuse_a_match_that_cannot_fit() {
    let (fixture, shallow, long) = escaped("page-budget-grep");
    let request = [
        ("branch", t("work")),
        ("pattern", t("needle")),
        ("path", t(&shallow)),
    ];
    let (items, count) = pages(&fixture, "file.grep", &request, |page| {
        let Some(resume @ SdkValue::Map(_)) = page.get("nextResume") else {
            return Vec::new();
        };
        let mut next = Vec::new();
        for (field, arg) in [
            ("path", "afterPath"),
            ("root", "afterRoot"),
            ("offset", "afterOffset"),
            ("line", "afterLine"),
            ("following", "afterFollowing"),
            ("proof", "afterProof"),
            ("done", "afterDone"),
            ("skipped", "afterSkipped"),
        ] {
            if let Some(value) = resume.get(field) {
                next.push((arg, value.clone()));
            }
        }
        next
    });
    let found: Vec<&str> = items.iter().filter_map(|i| i.get_text("path")).collect();
    let expected: Vec<String> = (0..FILES)
        .map(|n| format!("{shallow}/{}", name(n)))
        .collect();
    assert_eq!(
        found,
        expected.iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert!(count > 1, "{FILES} escaped matches fit one page");

    let file = format!("{long}/{}", "\u{1}".repeat(255));
    refused(
        &fixture,
        "file.grep",
        vec![
            ("branch", t("work")),
            ("pattern", t("needle")),
            ("path", t(&long)),
        ],
        &format!("match in {file}"),
    );
    fixture.cleanup();
}

#[test]
fn list_pages_charge_escaped_names_and_refuse_an_entry_that_cannot_fit() {
    let (fixture, shallow, long) = escaped("page-budget-list");
    let request = [("branch", t("work")), ("path", t(&shallow))];
    let (items, count) = pages(&fixture, "file.list", &request, |page| {
        match page.get("nextAfterName") {
            Some(name @ SdkValue::Text(_)) => vec![("afterName", name.clone())],
            _ => Vec::new(),
        }
    });
    let names: Vec<&str> = items.iter().filter_map(|i| i.get_text("name")).collect();
    let expected: Vec<String> = (0..FILES).map(name).collect();
    assert_eq!(
        names,
        expected.iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert!(count > 1, "{FILES} escaped entries fit one page");

    refused(
        &fixture,
        "file.list",
        vec![("branch", t("work")), ("path", t(&long))],
        &format!("entry {long}/{}", "\u{1}".repeat(255)),
    );
    fixture.cleanup();
}

#[test]
fn glob_pages_charge_escaped_paths_and_refuse_a_path_that_cannot_fit() {
    let (fixture, shallow, long) = escaped("page-budget-glob");
    let request = [
        ("branch", t("work")),
        ("pattern", t("**/*.txt")),
        ("path", t(&shallow)),
    ];
    let (items, count) = pages(&fixture, "file.glob", &request, |page| {
        match page.get("nextAfterPath") {
            Some(path @ SdkValue::Text(_)) => vec![("afterPath", path.clone())],
            _ => Vec::new(),
        }
    });
    let paths: Vec<&str> = items.iter().filter_map(|i| i.get_text("path")).collect();
    let expected: Vec<String> = (0..FILES)
        .map(|n| format!("{shallow}/{}", name(n)))
        .collect();
    assert_eq!(
        paths,
        expected.iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert!(items.iter().all(|i| i.get_text("type") == Some("file")));
    assert!(count > 1, "{FILES} escaped paths fit one page");

    let file = format!("{long}/{}", "\u{1}".repeat(255));
    refused(
        &fixture,
        "file.glob",
        vec![
            ("branch", t("work")),
            ("pattern", t("**")),
            ("path", t(&long)),
        ],
        &format!("path {file}"),
    );
    fixture.cleanup();
}
