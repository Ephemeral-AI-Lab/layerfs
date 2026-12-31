//! A directory listing costs its own entries (#352 finding 011.a1, SPEC §4):
//! the same 40-entry directory lists with the same work in a 70-file and a
//! 3,000-file tree, whose inode table is a level taller. Each entry's kind is
//! looked up in the tree's inode table; without a memo every lookup re-read the
//! table's upper pages, so the work per entry grew with the tree.
use crate::support;

use layerfs_protocol::sdk::SdkValue;
use std::fs;
use support::{items, Fixture};

const ENTRIES: usize = 40;

/// `/listed` with 40 files, beside `bulk` directories of 30 files each.
fn tree(source: &std::path::Path, bulk: usize) -> usize {
    let listed = source.join("listed");
    fs::create_dir_all(&listed).unwrap();
    for f in 0..ENTRIES {
        fs::write(
            listed.join(format!("f{f:02}.snap")),
            format!("snapshot {f}\n"),
        )
        .unwrap();
    }
    for b in 0..bulk {
        let dir = source.join(format!("bulk/u{b:04}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..30 {
            fs::write(dir.join(format!("f{f:02}.txt")), format!("u{b} f{f}\n")).unwrap();
        }
    }
    // every inode below the root: the listed directory and its files, `bulk/`
    // and its directories and files
    1 + ENTRIES + 1 + bulk * 31
}

#[test]
fn a_listing_costs_the_same_in_a_small_and_a_large_tree() {
    let mut observed = Vec::new();
    for bulk in [1usize, 100] {
        let fixture = Fixture::new(&format!("sdk-list-entries-{bulk}"), |s| tree(s, bulk));
        let list = || {
            fixture.call(
                "file.list",
                vec![
                    ("branch", SdkValue::text("main")),
                    ("path", SdkValue::text("/listed")),
                    ("pageSize", SdkValue::Int(1000)),
                    ("pagePos", SdkValue::Int(0)),
                ],
            )
        };
        let before = fixture.work();
        let value = list();
        let work = fixture.since(before);
        assert_eq!(items(&value).len(), ENTRIES);
        println!(
            "SDK_LIST_ENTRIES files={} work={work:?}",
            ENTRIES + bulk * 30
        );
        observed.push(work);
        fixture.cleanup();
    }
    let (small, large) = (observed[0], observed[1]);
    assert!(
        large.statements <= small.statements + 16 && large.object_ids <= small.object_ids + 8,
        "listing 40 entries costs more in the larger tree: {observed:?}"
    );
}

#[test]
fn list_after_name_resumes_in_constant_work_and_keeps_page_pos_compat() {
    let fixture = Fixture::new("sdk-list-after-name", |source| {
        let dir = source.join("big");
        fs::create_dir_all(&dir).unwrap();
        for i in 0..2000 {
            fs::write(dir.join(format!("e{i:04}.txt")), b"x\n").unwrap();
        }
        1 + 2000
    });

    let mut after: Option<String> = None;
    let mut seen = Vec::new();
    let mut first_work = None;
    let mut last_work = None;
    for _ in 0..32 {
        let mut args = vec![
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/big")),
            ("pageSize", SdkValue::Int(100)),
        ];
        if let Some(name) = &after {
            args.push(("afterName", SdkValue::text(name)));
        }
        let before = fixture.work();
        let page = fixture.call("file.list", args);
        let work = fixture.since(before);
        if first_work.is_none() {
            first_work = Some(work);
        }
        last_work = Some(work);
        for row in items(&page) {
            seen.push(row.get_text("name").unwrap().to_owned());
        }
        if after.is_some() {
            assert_eq!(page.get("nextPagePos"), Some(&SdkValue::Null));
        }
        assert_eq!(
            page.get_bool("hasMore"),
            page.get_text("nextAfterName").is_some()
        );
        match page.get_text("nextAfterName") {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(seen.len(), 2000);
    for (index, name) in seen.iter().enumerate() {
        assert_eq!(name, &format!("e{index:04}.txt"));
    }
    let (first, last) = (first_work.unwrap(), last_work.unwrap());
    assert!(
        last.object_ids <= first.object_ids * 2 + 4,
        "last page with afterName must read O(page) objects: first={first:?}, last={last:?}"
    );

    // Legacy pagePos remains supported.
    let legacy = fixture.call(
        "file.list",
        vec![
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/big")),
            ("pageSize", SdkValue::Int(5)),
            ("pagePos", SdkValue::Int(100)),
        ],
    );
    let legacy_items = items(&legacy);
    assert_eq!(legacy_items.len(), 5);
    assert_eq!(legacy_items[0].get_text("name"), Some("e0100.txt"));
    assert_eq!(legacy.get_text("nextAfterName"), Some("e0104.txt"));
    fixture.cleanup();
}

#[test]
fn cursor_list_and_glob_traverse_10020_entries_in_50_item_pages() {
    let fixture = Fixture::new("sdk-cursor-10020", |source| {
        for n in 0..10_020 {
            fs::write(source.join(format!("f{n:05}")), b"").unwrap();
        }
        10_020
    });
    for (method, pattern, cursor_arg, next_field) in [
        ("file.list", None, "afterName", "nextAfterName"),
        ("file.glob", Some("/f*"), "afterPath", "nextAfterPath"),
    ] {
        let mut count = 0usize;
        let mut cursor: Option<String> = None;
        for page_num in 1..=201 {
            let mut args = vec![
                ("branch", SdkValue::text("main")),
                ("path", SdkValue::text("/")),
                ("pageSize", SdkValue::Int(50)),
            ];
            if let Some(pat) = pattern {
                args.push(("pattern", SdkValue::text(pat)));
            }
            if let Some(after) = &cursor {
                args.push((cursor_arg, SdkValue::text(after)));
            }
            let result = fixture.call(method, args);
            let page_items = items(&result);
            for (offset, row) in page_items.iter().enumerate() {
                let expected = format!("/f{:05}", count + offset);
                assert_eq!(row.get_text("path"), Some(expected.as_str()));
            }
            count += page_items.len();
            assert_eq!(
                result.get_bool("hasMore"),
                page_num < 201,
                "{method} page {page_num}"
            );
            cursor = result.get_text(next_field).map(str::to_owned);
            assert_eq!(cursor.is_some(), page_num < 201, "{method} page {page_num}");
        }
        assert_eq!(count, 10_020, "{method}");
    }
    fixture.cleanup();
}
