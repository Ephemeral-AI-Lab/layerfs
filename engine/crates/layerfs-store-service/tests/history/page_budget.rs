//! Operator history listings charge each item as it is answered, always take
//! a page's first item and never answer `hasMore` without a way to continue.
use crate::support;

use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_store_service::filesystem::{facts::value_bytes, text::window::BYTES};
use layerfs_store_service::{families::operator, lookup};
use std::fs;
use support::Fixture;

fn t(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn operate(f: &Fixture, method: &str, mut fields: Vec<(&str, SdkValue)>) -> SdkValue {
    fields.push(("project", t("installed")));
    let call = SdkCall {
        method: method.into(),
        args: SdkValue::Map(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()),
    };
    operator::dispatch(&f.service, &call).unwrap()
}

/// Every page of `method` through `nextAfter` alone at the largest page
/// size: each fits the answer budget, and each that says more has items and
/// a cursor. Returns the items and the number of pages.
fn keyed_pages(f: &Fixture, method: &str, fields: &[(&str, SdkValue)]) -> (Vec<SdkValue>, usize) {
    let (mut items, mut after) = (Vec::new(), None::<SdkValue>);
    for pages in 1..=1_000 {
        let mut args = fields.to_vec();
        args.push(("pageSize", SdkValue::Int(1000)));
        if let Some(after) = &after {
            args.push(("after", after.clone()));
        }
        let page = operate(f, method, args);
        let Some(SdkValue::List(found)) = page.get("items") else {
            panic!("{method} answers items: {page:?}");
        };
        assert!(
            value_bytes(&SdkValue::List(found.clone())) <= BYTES,
            "{method} page {pages} holds {} bytes",
            value_bytes(&SdkValue::List(found.clone()))
        );
        items.extend(found.iter().cloned());
        if !page.get_bool("hasMore") {
            return (items, pages);
        }
        assert!(
            !found.is_empty(),
            "{method} says more with no item: {page:?}"
        );
        let next = page.get("nextAfter").cloned().unwrap_or_default();
        assert_ne!(next, SdkValue::Null, "{method} says more with no cursor");
        after = Some(next);
    }
    panic!("{method} did not finish");
}

#[test]
fn admit_takes_the_first_item_and_refuses_one_that_cannot_fit_alone() {
    let named = || "Commit 00".to_owned();
    // A page's first item is taken at any size its budget holds.
    assert_eq!(lookup::admit(0, 1, 0, 100, 100, named), Ok(true));
    // Later items end the page at the count or the budget.
    assert_eq!(lookup::admit(1, 1, 10, 10, 100, named), Ok(false));
    assert_eq!(lookup::admit(1, 9, 60, 41, 100, named), Ok(false));
    assert_eq!(lookup::admit(1, 9, 60, 40, 100, named), Ok(true));
    // An item larger than the whole budget is refused by name, never
    // answered as an empty page that says more.
    let refused = lookup::admit(0, 9, 0, 101, 100, named).unwrap_err();
    assert_eq!(refused.code, "Capacity");
    assert!(refused.message.contains("Commit 00"), "{refused:?}");
    assert_eq!(refused.detail.get_text("item"), Some("Commit 00"));
    assert_eq!(refused.detail.get_int("bytes"), Some(101));
    assert_eq!(refused.detail.get_int("budget"), Some(100));
}

/// Messages at the 4,096-byte limit, all newlines: each answers as about
/// 8 KiB of JSON, which an estimate of message bytes plus 1 KiB undercounts.
#[test]
fn revisions_charge_escaped_messages_and_always_continue() {
    let f = Fixture::new("operator-page-budget-revisions", |source| {
        fs::write(source.join("f.txt"), "v0\n").unwrap();
        1
    });
    f.fork("work");
    let writes = 12;
    for i in 1..=writes {
        let message = format!("r{i:02}{}", "\n".repeat(4_093));
        assert_eq!(message.len(), 4_096);
        f.call(
            "file.write",
            vec![
                ("branch", t("work")),
                ("path", t("/f.txt")),
                ("content", t(&format!("v{i}\n"))),
                ("message", t(&message)),
            ],
        );
    }
    let fields = [("branch", t("work")), ("path", t("/f.txt"))];
    let (items, pages) = keyed_pages(&f, "backend.store.fs.list_revisions", &fields);
    let messages = items
        .iter()
        .filter(|item| item.get_text("message").is_some_and(|m| m.len() == 4_096))
        .count();
    assert_eq!(messages, writes);
    assert!(pages >= 3, "{writes} escaped messages fit {pages} pages");
    let mut ids: Vec<_> = items.iter().map(|i| i.get_text("commit")).collect();
    ids.dedup();
    assert_eq!(ids.len(), items.len());
    f.cleanup();
}

/// A merge Commit whose units alone exceed the answer budget still lists:
/// its storage row is charged as answered, not as the whole Commit.
#[test]
fn commit_storage_lists_a_merge_whose_units_exceed_the_budget() {
    let f = Fixture::new("operator-page-budget-units", |source| {
        fs::write(source.join("a.txt"), "a\n").unwrap();
        fs::write(source.join("b.txt"), "b\n").unwrap();
        2
    });
    f.fork("l");
    f.fork("r");
    for (branch, path) in [("l", "/a.txt"), ("r", "/b.txt")] {
        f.call(
            "file.write",
            vec![
                ("branch", t(branch)),
                ("path", t(path)),
                ("content", t("changed\n")),
            ],
        );
    }
    let patterns: Vec<SdkValue> = (0..500)
        .map(|i| t(&format!("/p{i:04}{}/", "x".repeat(100))))
        .collect();
    assert!(value_bytes(&SdkValue::List(patterns.clone())) > BYTES);
    let units = SdkValue::List(vec![SdkValue::map([
        ("name", t("big")),
        ("patterns", SdkValue::List(patterns)),
    ])]);
    let merged = f.call(
        "branch.merge",
        vec![
            ("branch", t("l")),
            ("with", t("r")),
            ("name", t("m")),
            ("units", units),
        ],
    );
    let commit = merged.get_text("commit").unwrap().to_owned();
    let (items, _) = keyed_pages(
        &f,
        "backend.store.branch.list_commit_storage",
        &[("branch", t("m"))],
    );
    assert_eq!(items[0].get_text("commit"), Some(commit.as_str()));
    f.cleanup();
}
