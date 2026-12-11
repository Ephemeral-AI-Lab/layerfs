//! `home.log`'s Store, exclusion and write-class filters and its page size:
//! `--store` matches a line's `argv` words (a removed project still counts),
//! `--not-by` and `--not-tag` leave lines out and keep lines without a
//! caller or tag, `--untagged` keeps only untagged lines, `--writes` asks
//! the classifier [`calls::page`] is given, the cursor carries every one of
//! them, and a page holds its limit up to [`calls::PAGE_BYTES`] of stored
//! lines.
use layerfs_home::disk::paths;
use layerfs_home::log::calls::{self, Filter, PAGE_BYTES};
use layerfs_protocol::sdk::SdkValue;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Home(PathBuf);

impl Home {
    /// A folder holding the call log `lines` (oldest first) and nothing
    /// else: `page` reads only the call log files.
    fn with(label: &str, lines: &[Line]) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "layerfs-log-filters-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(paths::trace_dir(&dir)).unwrap();
        let mut text = String::new();
        for (at, line) in lines.iter().enumerate() {
            text.push_str(&line.stored(1_000 + at as i64));
            text.push('\n');
        }
        fs::write(paths::calls_file(&dir), text).unwrap();
        Self(dir)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One stored line: its argv, caller, tag and outcome.
#[derive(Clone, Default)]
struct Line {
    argv: Vec<String>,
    caller: Option<&'static str>,
    tag: Option<&'static str>,
    refused: Option<&'static str>,
}

fn line(argv: &[&str]) -> Line {
    Line {
        argv: argv.iter().map(|word| (*word).to_owned()).collect(),
        ..Line::default()
    }
}

impl Line {
    fn by(self, caller: &'static str) -> Self {
        Line {
            caller: Some(caller),
            ..self
        }
    }

    fn tagged(self, tag: &'static str) -> Self {
        Line {
            tag: Some(tag),
            ..self
        }
    }

    fn refused(self, code: &'static str) -> Self {
        Line {
            refused: Some(code),
            ..self
        }
    }

    fn stored(&self, at: i64) -> String {
        let mut fields = vec![
            ("v", SdkValue::Int(1)),
            ("at", SdkValue::Int(at)),
            ("ms", SdkValue::Int(1)),
            ("client", SdkValue::text("cli")),
            (
                "argv",
                SdkValue::List(self.argv.iter().map(SdkValue::text).collect()),
            ),
            ("outcome", SdkValue::text(self.refused.unwrap_or("ok"))),
        ];
        fields.extend(self.tag.map(|tag| ("tag", SdkValue::text(tag))));
        fields.extend(self.caller.map(|caller| ("caller", SdkValue::text(caller))));
        layerfs_home::json::print(&SdkValue::Map(
            fields.into_iter().map(|(n, v)| (n.to_owned(), v)).collect(),
        ))
    }
}

/// The test classifier: these calls are of the write class.
fn writes(call: &str) -> bool {
    matches!(call, "file.write" | "workspace.commit" | "store.remove")
}

fn items(answer: &SdkValue) -> &[SdkValue] {
    match answer.get("items") {
        Some(SdkValue::List(items)) => items,
        _ => &[],
    }
}

/// Each row's `argv` joined with spaces, newest first.
fn argvs(answer: &SdkValue) -> Vec<String> {
    (items(answer).iter())
        .map(|row| match row.get("argv") {
            Some(SdkValue::List(words)) => (words.iter())
                .map(|w| match w {
                    SdkValue::Text(text) => text.as_str(),
                    _ => "?",
                })
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        })
        .collect()
}

fn page(home: &Home, filter: &Filter, cursor: Option<&str>, limit: Option<i64>) -> SdkValue {
    calls::page(&home.0, filter, cursor, limit, writes).unwrap()
}

fn refused(home: &Home, filter: &Filter, cursor: Option<&str>) -> String {
    calls::page(&home.0, filter, cursor, None, writes)
        .unwrap_err()
        .code
}

/// `--store` names a Store's calls by their words: a project of it (also
/// one removed since: no project list is read), the Store argument of a
/// `store` or `backup` call, or after `--store`; not a project of a Store
/// whose name only starts with it, nor the name as another call's word or
/// as a machine or bucket of a `store` or `backup` call.
#[test]
fn the_store_filter_matches_its_projects_and_its_own_calls_by_their_words() {
    let home = Home::with(
        "store",
        &[
            line(&["backup", "restore", "r2", "f", "shop"]),
            line(&["file", "write", "shop/api", "main", "<4 bytes>"]),
            line(&["project", "init", "shop/gone", "<9 bytes>"]),
            line(&["file", "read", "shopping/web", "main", "<4 bytes>"]),
            line(&["store", "get", "shop"]),
            line(&["backup", "create", "shop", "r2"]),
            line(&["project", "list", "--store", "shop"]),
            line(&["sandbox", "log", "s1", "--store", "shop"]),
            line(&["branch", "fork", "lab/x", "shop", "main"]),
            line(&["store", "list"]),
            line(&["store", "get", "shopping"]),
            line(&["store", "list", "--machine", "shop"]),
            line(&["store", "move", "lab", "shop"]),
            line(&["backup", "create", "lab", "shop"]),
            line(&["backup", "doctor", "shop"]),
            line(&["backup", "restore", "shop", "f", "lab"]),
        ],
    );
    let filter = Filter {
        store: Some("shop".to_owned()),
        ..Filter::default()
    };
    assert_eq!(
        argvs(&page(&home, &filter, None, None)),
        [
            "sandbox log s1 --store shop",
            "project list --store shop",
            "backup create shop r2",
            "store get shop",
            "project init shop/gone <9 bytes>",
            "file write shop/api main <4 bytes>",
            "backup restore r2 f shop",
        ]
    );
    // with the project filter both must match
    let both = Filter {
        project: Some("shop/api".to_owned()),
        ..filter.clone()
    };
    assert_eq!(
        argvs(&page(&home, &both, None, None)),
        ["file write shop/api main <4 bytes>"]
    );
    // the cursor carries it
    let first = page(&home, &filter, None, Some(2));
    let cursor = first.get_text("next_cursor").expect("a next page");
    let rest = page(&home, &Filter::default(), Some(cursor), None);
    assert_eq!(argvs(&rest).len(), 5);
    assert_eq!(argvs(&rest)[0], "backup create shop r2");
    let other = Filter {
        store: Some("lab".to_owned()),
        ..Filter::default()
    };
    assert_eq!(refused(&home, &other, Some(cursor)), "InvalidInput");
    // a Store name can hold no `/`
    let project = Filter {
        store: Some("shop/api".to_owned()),
        ..Filter::default()
    };
    assert_eq!(refused(&home, &project, None), "InvalidInput");
}

fn exclusions() -> Home {
    Home::with(
        "exclude",
        &[
            line(&["project", "list"]).by("dsh-admin"),
            line(&["file", "read", "shop/api", "main", "<6 bytes>"])
                .by("dsh_s1")
                .tagged("host.files:1"),
            line(&["file", "write", "shop/api", "main", "<6 bytes>"])
                .by("dsh_s1_sub")
                .tagged("agent:t1"),
            line(&["store", "get", "shop"]),
            line(&["workspace", "commit", "s:w"])
                .by("claude_code_x")
                .refused("Conflict"),
        ],
    )
}

/// `--not-by` and `--not-tag` leave lines out (each as `--by` and `--tag`
/// match) and keep lines with no caller or no tag; `--untagged` keeps only
/// untagged lines and is refused with `--tag`; a `not_tag` entry no tag
/// can be is refused.
#[test]
fn not_by_not_tag_and_untagged_leave_lines_out() {
    let home = exclusions();
    let only = |filter: Filter| argvs(&page(&home, &filter, None, None));
    let not_admin = only(Filter {
        not_by: Some("dsh-admin".to_owned()),
        ..Filter::default()
    });
    assert_eq!(not_admin.len(), 4, "{not_admin:?}");
    assert!(
        not_admin.contains(&"store get shop".to_owned()),
        "no caller stays"
    );
    // a prefix entry and a comma list, as --by takes them
    let not_dsh = only(Filter {
        not_by: Some("dsh-admin,dsh_s1_".to_owned()),
        ..Filter::default()
    });
    assert_eq!(not_dsh, ["workspace commit s:w", "store get shop"]);
    // with --by: a prefix minus one of its callers
    let sub_only = only(Filter {
        by: Some("dsh_s1_".to_owned()),
        not_by: Some("dsh_s1".to_owned()),
        ..Filter::default()
    });
    assert_eq!(sub_only, ["file write shop/api main <6 bytes>"]);
    // a tag prefix ending in `:` and a whole tag; untagged lines stay
    let not_host = only(Filter {
        not_tag: vec!["host.files:".to_owned()],
        ..Filter::default()
    });
    assert_eq!(not_host.len(), 4);
    assert!(!not_host.iter().any(|argv| argv.starts_with("file read")));
    let neither = only(Filter {
        not_tag: vec!["host.files:".to_owned(), "agent:t1".to_owned()],
        ..Filter::default()
    });
    assert_eq!(
        neither,
        ["workspace commit s:w", "store get shop", "project list"]
    );
    // a tag without `:` is whole: `agent:` is no prefix of `agent:t1` here
    let whole = only(Filter {
        not_tag: vec!["agent".to_owned()],
        ..Filter::default()
    });
    assert_eq!(whole.len(), 5);
    let untagged = Filter {
        untagged: true,
        ..Filter::default()
    };
    assert_eq!(only(untagged.clone()), neither);
    let with_tag = Filter {
        tag: Some("agent:".to_owned()),
        ..untagged
    };
    assert_eq!(refused(&home, &with_tag, None), "InvalidInput");
    for bad in ["", "a\nb", &"t".repeat(calls::MAX_TAG + 1)] {
        let filter = Filter {
            not_tag: vec![bad.to_owned()],
            ..Filter::default()
        };
        assert_eq!(refused(&home, &filter, None), "InvalidInput", "{bad:?}");
    }
}

/// `--writes` keeps the calls the classifier calls writes, refused ones
/// too; the cursor carries it and the exclusions, and a cursor given with
/// a different one is refused.
#[test]
fn writes_keeps_the_write_class_and_the_cursor_carries_the_new_filters() {
    let home = exclusions();
    let filter = Filter {
        writes: true,
        ..Filter::default()
    };
    assert_eq!(
        argvs(&page(&home, &filter, None, None)),
        ["workspace commit s:w", "file write shop/api main <6 bytes>"]
    );
    let first = page(&home, &filter, None, Some(1));
    assert_eq!(argvs(&first), ["workspace commit s:w"]);
    let cursor = first.get_text("next_cursor").expect("a next page");
    let rest = page(&home, &Filter::default(), Some(cursor), None);
    assert_eq!(argvs(&rest), ["file write shop/api main <6 bytes>"]);
    assert_eq!(rest.get("next_cursor"), Some(&SdkValue::Null));
    // the same filter again is admitted, another is refused
    assert_eq!(argvs(&page(&home, &filter, Some(cursor), None)).len(), 1);
    let other = Filter {
        untagged: true,
        ..Filter::default()
    };
    assert_eq!(refused(&home, &other, Some(cursor)), "InvalidInput");
    // the exclusions travel in the cursor too
    let excluding = Filter {
        not_by: Some("dsh-admin".to_owned()),
        not_tag: vec!["host.files:".to_owned()],
        untagged: false,
        ..Filter::default()
    };
    let first = page(&home, &excluding, None, Some(2));
    let cursor = first.get_text("next_cursor").expect("a next page");
    let rest = page(&home, &Filter::default(), Some(cursor), None);
    assert_eq!(argvs(&rest), ["file write shop/api main <6 bytes>"]);
    let changed = Filter {
        not_tag: vec!["agent:".to_owned()],
        ..Filter::default()
    };
    assert_eq!(refused(&home, &changed, Some(cursor)), "InvalidInput");
    // the same tags in another order are the same filter
    let two = |tags: [&str; 2]| Filter {
        not_tag: tags.map(str::to_owned).to_vec(),
        ..Filter::default()
    };
    let first = page(&home, &two(["host.files:", "agent:t9"]), None, Some(1));
    let cursor = first.get_text("next_cursor").expect("a next page");
    let reordered = page(&home, &two(["agent:t9", "host.files:"]), Some(cursor), None);
    assert!(!argvs(&reordered).is_empty());
}

/// A page holds its limit: 1000 lines of about 300 bytes (64 KiB of stored
/// lines cut such a page short) come back whole with no cursor; lines past
/// [`PAGE_BYTES`] end a page early, and it says so with a cursor.
#[test]
fn a_page_holds_its_limit_up_to_its_byte_budget() {
    let lines = |size: usize| -> Vec<Line> {
        (0..1000)
            .map(|at| line(&["file", "write", "shop/api", "main", &format!("{at:0size$}")]))
            .collect()
    };
    let home = Home::with("limit", &lines(220));
    let whole = page(&home, &Filter::default(), None, Some(1000));
    assert_eq!(items(&whole).len(), 1000);
    assert_eq!(whole.get("next_cursor"), Some(&SdkValue::Null));
    let size = fs::metadata(paths::calls_file(&home.0)).unwrap().len();
    assert!(size > 64 << 10 && size < PAGE_BYTES as u64, "{size}");

    let home = Home::with("budget", &lines(1500));
    let short = page(&home, &Filter::default(), None, Some(1000));
    let held = items(&short).len();
    assert!(held > 600 && held < 1000, "{held}");
    let cursor = short
        .get_text("next_cursor")
        .expect("a short page has a cursor");
    let rest = page(&home, &Filter::default(), Some(cursor), Some(1000));
    assert_eq!(held + items(&rest).len(), 1000);
    assert_eq!(rest.get("next_cursor"), Some(&SdkValue::Null));
}
