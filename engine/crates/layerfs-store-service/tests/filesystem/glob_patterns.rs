//! `file.glob` with several globs: a path is a result when any of
//! `pattern` and `patterns` matches it, each answered once as a folder
//! listing's entry `{ path, type, inode }`, in walk order, paged by
//! `afterPath` like one glob. A glob with a `/` is matched from `/`, one
//! without matches a name at any depth.
use crate::support;

use layerfs_protocol::sdk::SdkValue;
use support::{items, Fixture};

fn t(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn seeded(label: &str) -> Fixture {
    let fixture = Fixture::new(label, |source| {
        std::fs::create_dir_all(source.join("docs/deep")).unwrap();
        std::fs::create_dir_all(source.join("src")).unwrap();
        for path in [
            "a.txt",
            "README.md",
            "docs/b.md",
            "docs/deep/c.md",
            "src/d.rs",
        ] {
            std::fs::write(source.join(path), "x\n").unwrap();
        }
        8
    });
    fixture.fork("work");
    fixture
}

fn glob(fixture: &Fixture, fields: Vec<(&str, SdkValue)>) -> SdkValue {
    let mut fields = fields;
    fields.push(("branch", t("work")));
    fixture.call("file.glob", fields)
}

fn paths(value: &SdkValue) -> Vec<&str> {
    items(value)
        .iter()
        .map(|item| item.get_text("path").unwrap_or("<none>"))
        .collect()
}

#[test]
fn several_globs_answer_each_matching_path_once_as_an_entry() {
    let fixture = seeded("glob-patterns-union");
    let patterns = SdkValue::List(vec![t("/src/*.rs"), t("*.md")]);
    let both = glob(
        &fixture,
        vec![("pattern", t("/*.txt")), ("patterns", patterns.clone())],
    );
    assert_eq!(
        paths(&both),
        [
            "/README.md",
            "/a.txt",
            "/docs/b.md",
            "/docs/deep/c.md",
            "/src/d.rs"
        ]
    );
    for item in items(&both) {
        assert_eq!(item.get_text("type"), Some("file"), "{item:?}");
        assert!(item.get_int("inode").is_some(), "{item:?}");
    }
    // a glob given twice, or one another covers, answers a path once
    let twice = glob(
        &fixture,
        vec![
            ("pattern", t("*.md")),
            ("patterns", SdkValue::List(vec![t("**/*.md")])),
        ],
    );
    assert_eq!(
        paths(&twice),
        ["/README.md", "/docs/b.md", "/docs/deep/c.md"]
    );
    // a folder is an entry of type dir; a glob with a / is matched from /
    let folders = glob(
        &fixture,
        vec![
            ("pattern", t("docs/*")),
            ("patterns", SdkValue::List(vec![t("src")])),
        ],
    );
    assert_eq!(paths(&folders), ["/docs/b.md", "/docs/deep", "/src"]);
    assert_eq!(items(&folders)[1].get_text("type"), Some("dir"));
    // under a folder, a glob anchored elsewhere matches nothing
    let under = glob(
        &fixture,
        vec![
            ("pattern", t("src/*.rs")),
            ("patterns", SdkValue::List(vec![t("*.md")])),
            ("path", t("/docs")),
        ],
    );
    assert_eq!(paths(&under), ["/docs/b.md", "/docs/deep/c.md"]);
    // a page of one at a time walks the same union
    let mut walked = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut fields = vec![
            ("pattern", t("/*.txt")),
            ("patterns", patterns.clone()),
            ("pageSize", SdkValue::Int(1)),
        ];
        if let Some(after) = &after {
            fields.push(("afterPath", t(after)));
        }
        let page = glob(&fixture, fields);
        walked.extend(paths(&page).into_iter().map(str::to_owned));
        match page.get_text("nextAfterPath") {
            Some(next) => after = Some(next.to_owned()),
            None => break,
        }
    }
    assert_eq!(walked, paths(&both));
    fixture.cleanup();
}

#[test]
fn patterns_must_be_globs_and_list_glob_grep_reject_numbered_page() {
    let fixture = seeded("glob-patterns-refused");
    for patterns in [
        t("*.md"),
        SdkValue::List(vec![t("")]),
        SdkValue::List(vec![SdkValue::Int(1)]),
    ] {
        let refusal = fixture
            .try_call(
                "file.glob",
                vec![
                    ("branch", t("work")),
                    ("pattern", t("*.txt")),
                    ("patterns", patterns.clone()),
                ],
            )
            .expect_err("not a list of globs");
        assert_eq!(refusal.code, "InvalidInput", "{patterns:?}: {refusal:?}");
    }
    for page_val in [SdkValue::Int(1), SdkValue::Int(2), SdkValue::Null] {
        for (method, mut fields) in [
            ("file.list", vec![("branch", t("work")), ("path", t("/"))]),
            (
                "file.glob",
                vec![("branch", t("work")), ("pattern", t("*.txt"))],
            ),
            (
                "file.glob",
                vec![
                    ("branch", t("work")),
                    ("pattern", t("*.txt")),
                    ("patterns", SdkValue::List(vec![t("*.md")])),
                ],
            ),
            (
                "file.grep",
                vec![("branch", t("work")), ("pattern", t("x"))],
            ),
        ] {
            fields.push(("page", page_val.clone()));
            fields.push(("pageSize", SdkValue::Int(10)));
            let refusal = fixture
                .try_call(method, fields)
                .expect_err("numbered page must be refused");
            assert_eq!(
                refusal.code, "InvalidInput",
                "{method} page={page_val:?}: {refusal:?}"
            );
        }
    }
    fixture.cleanup();
}

#[test]
fn anchored_glob_resumes_inside_a_nested_folder_before_its_sibling() {
    let fixture = Fixture::new("anchored-glob-resume", |source| {
        for dir in ["a/b/c", "a/b/copy", "a/bb"] {
            std::fs::create_dir_all(source.join(dir)).unwrap();
            for name in ["one.md", "two.md"] {
                std::fs::write(source.join(dir).join(name), b"text").unwrap();
            }
        }
        11
    });
    fixture.fork("work");
    let page = glob(
        &fixture,
        vec![
            ("pattern", t("a/b/**/*.md")),
            ("afterPath", t("/a/b/c/one.md")),
        ],
    );
    assert_eq!(
        paths(&page),
        ["/a/b/c/two.md", "/a/b/copy/one.md", "/a/b/copy/two.md"]
    );
    fixture.cleanup();
}

#[test]
fn resume_crosses_a_full_directory_window_and_returns_to_the_parent() {
    let fixture = Fixture::new("glob-window-resume", |source| {
        std::fs::create_dir(source.join("a")).unwrap();
        for i in 0..=256 {
            std::fs::write(source.join(format!("a/{i:03}.md")), b"x").unwrap();
        }
        std::fs::write(source.join("b.md"), b"x").unwrap();
        259
    });
    fixture.fork("work");
    let page = glob(
        &fixture,
        vec![
            ("pattern", t("*.md")),
            ("afterPath", t("/a/191.md")),
            ("pageSize", SdkValue::Int(100)),
        ],
    );
    let mut expected: Vec<_> = (192..=256).map(|i| format!("/a/{i:03}.md")).collect();
    expected.push("/b.md".to_owned());
    assert_eq!(paths(&page), expected);
    fixture.cleanup();
}
