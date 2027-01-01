//! `file.glob` and `file.grep` read the folders and the files they come to
//! next together (#412). What they answer, and in which order, stays that of
//! a walk that reads one at a time: every page against the source tree, and a
//! folder that cannot be read refuses the pages that need it and no other. On
//! SQLite, and on PostgreSQL (NOT_RUN without `LAYERFS_TEST_POSTGRES_URL`),
//! where a search that ends in the first folder it comes to makes no round
//! trip for the others. Opens with `Store::open` (64 KiB `rt::CACHE_BYTES`,
//! not the SDK's 16 MiB `SDK_CACHE_BYTES`); `file.glob` and `file.grep` read
//! through `Cached` / `ReadCache` / `KeptReads` rather than `CanonicalCache`
//! and compare costs between two searches without pinning fixed counts.
use crate::level_refusals::{content, content_root, remove_location};
use crate::rt;

use layerfs_content::filesystem::tree::directory::{decode_directory_page, DirectoryPage};
use layerfs_protocol::sdk::SdkValue;
use rt::{path_arg as path, t, Opened, Store};
use std::fs;
use std::path::Path;

/// More folders than one read takes, folders in folders, an empty one and
/// one of more names than a page.
fn build(source: &Path) {
    for n in 0..100 {
        let folder = source.join(format!("many/m{n:03}/sub"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("b"), format!("{n}\n")).unwrap();
        fs::write(folder.with_file_name("a"), format!("{n}\n")).unwrap();
    }
    fs::create_dir_all(source.join("deep/1/2/3/4")).unwrap();
    fs::write(source.join("deep/1/2/3/4/leaf"), "leaf\n").unwrap();
    fs::create_dir_all(source.join("empty")).unwrap();
    fs::create_dir_all(source.join("wide")).unwrap();
    for n in 0..270 {
        fs::write(source.join(format!("wide/w{n:03}")), format!("{n}\n")).unwrap();
    }
    fs::write(source.join("z"), "z\n").unwrap();
}

/// Every path below `folder` as a walk meets it: names in order, a folder
/// before what it holds.
fn walked(folder: &Path, at: &str, out: &mut Vec<String>) {
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    for name in names {
        let below = format!("{at}/{name}");
        out.push(below.clone());
        if folder.join(&name).is_dir() {
            walked(&folder.join(&name), &below, out);
        }
    }
}

/// One page of `file.glob` below `/`: its paths, and whether there are more.
fn page(
    opened: &Opened,
    pattern: &str,
    size: usize,
    more: &[(&'static str, &str)],
) -> Result<(Vec<String>, bool), String> {
    let mut fields = vec![
        ("branch", t("main")),
        path("/"),
        ("pattern", t(pattern)),
        ("pageSize", SdkValue::Int(size as i64)),
    ];
    fields.extend(more.iter().map(|(name, value)| (*name, t(value))));
    let reply = opened.call("file.glob", fields)?;
    let Some(SdkValue::List(items)) = reply.get("items") else {
        panic!("items: {reply:?}");
    };
    let paths = items.iter().map(|item| item.get_text("path").unwrap());
    let paths = paths.map(str::to_owned).collect();
    Ok((paths, reply.get_bool("hasMore")))
}

/// Every page of `size` paths, each after the last path of the one before.
fn pages(
    opened: &Opened,
    pattern: &str,
    size: usize,
    more: &[(&'static str, &str)],
) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    loop {
        let after = all.last().cloned();
        let mut fields = more.to_vec();
        fields.extend(after.as_deref().map(|after| ("afterPath", after)));
        let (paths, rest) = page(opened, pattern, size, &fields).unwrap();
        assert!(!rest || !paths.is_empty(), "more after {after:?}");
        all.extend(paths);
        if !rest {
            return all;
        }
    }
}

fn walks(mut store: Store) {
    let source = store.dir.join("source");
    build(&source);
    let mut all = Vec::new();
    walked(&source, "", &mut all);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("walks");
    let only = |keep: &dyn Fn(&str) -> bool| -> Vec<String> {
        all.iter().filter(|path| keep(path)).cloned().collect()
    };
    for size in [1000, 97, 9] {
        assert_eq!(pages(&opened, "*", size, &[]), all, "pages of {size}");
    }
    let anchored = only(&|path| path.starts_with("/many/m1") && path.ends_with("/sub/b"));
    assert_eq!(pages(&opened, "/many/m1*/sub/b", 7, &[]), anchored);
    let without = only(&|path| !path.contains("/sub"));
    assert_eq!(pages(&opened, "*", 100, &[("exclude", "sub")]), without);
    opened.stop();

    // One folder's page is gone. A page asks for one path more than it holds
    // to say that there are more, so the folder is needed from the page on
    // that ends with it.
    let folder = "/many/m020";
    remove_location(&store, content_root(&store, folder));
    let opened = store.open("damaged");
    let at = all.iter().position(|path| path == folder).unwrap();
    let before = page(&opened, "*", at, &[]).unwrap();
    assert_eq!(before, (all[..at].to_vec(), true));
    for size in [at + 1, at + 2, 1000] {
        let refused = page(&opened, "*", size, &[]);
        assert!(refused.is_err(), "a page of {size}: {refused:?}");
    }
    assert!(page(&opened, "*", 1, &[("afterPath", folder)]).is_err());
    let next = page(&opened, "*", 1000, &[("afterPath", "/many/m021")]).unwrap();
    let from = all.iter().position(|path| path == "/many/m021").unwrap();
    assert_eq!(next, (all[from + 1..].to_vec(), false));
    let without = only(&|path| path != folder && !path.starts_with("/many/m020/"));
    assert_eq!(pages(&opened, "*", 1000, &[("exclude", "m020")]), without);
    opened.stop();
}

#[test]
fn sqlite_a_walk_that_reads_ahead_answers_as_one_that_does_not() {
    walks(Store::sqlite("search-ahead-sqlite"));
}

#[test]
fn postgresql_a_walk_that_reads_ahead_answers_as_one_that_does_not() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("search_ahead") {
        walks(store);
    }
}

/// Folders of several directory pages, whose pages of one level the walk
/// reads together.
fn wide(mut store: Store) {
    let source = store.dir.join("source");
    for folder in ["wide/e0", "wide/f1", "wide/f2", "wide/f3"] {
        let folder = source.join(folder);
        fs::create_dir_all(&folder).unwrap();
        for n in 0..300 {
            fs::write(folder.join(format!("a-name-of-some-length-{n:03}")), "x\n").unwrap();
        }
    }
    let mut all = Vec::new();
    walked(&source, "", &mut all);
    store.init(&source, &mut |_, _| {});
    let opened = store.open("wide");
    for size in [1000, 97] {
        assert_eq!(pages(&opened, "*", size, &[]), all, "pages of {size}");
    }
    opened.stop();

    // A search that ends in the first folder reads nothing for those behind
    // it: it costs what it costs with them left out. Both read the same
    // folder of the same Store. Another folder is no measure: how many reads
    // one takes depends on how its files' times were packed.
    for (method, pattern) in [("file.glob", "*"), ("file.grep", "x")] {
        let cost = |left_out: &str| {
            let opened = store.open("first");
            let before = opened.work();
            let fields = vec![
                ("branch", t("main")),
                path("/wide"),
                ("pattern", t(pattern)),
                ("pageSize", SdkValue::Int(1)),
                ("exclude", t(left_out)),
            ];
            opened.call(method, fields).unwrap();
            let work = rt::total(&rt::since(&opened.work(), &before));
            opened.stop();
            (work.round_trips, work.statements, work.returned_bytes)
        };
        let (alone, first) = (cost("f?"), cost("none"));
        println!("SEARCH_AHEAD {method} alone={alone:?} first={first:?}");
        assert_eq!(first, alone, "{method}");
    }

    // A page below the root page of a folder is gone, which the walk asks for
    // together with those of the folder before it.
    let folder = "/wide/f2";
    let (_, root) = content(&store, folder);
    let DirectoryPage::Branch { children, .. } = decode_directory_page(&root).unwrap() else {
        panic!("{folder} has one directory page");
    };
    remove_location(&store, children[0].1);
    let opened = store.open("damaged");
    let after = |path: &str, size| page(&opened, "*", size, &[("afterPath", path)]);
    let names = |path: &str| {
        let at = all.iter().position(|other| other == path).unwrap();
        all[at + 1..at + 301].to_vec()
    };
    assert_eq!(after("/wide/f1", 300), Ok((names("/wide/f1"), true)));
    assert!(after("/wide/f1", 301).is_err());
    assert!(after(folder, 1).is_err());
    assert_eq!(after("/wide/f3", 300), Ok((names("/wide/f3"), false)));
    opened.stop();
}

#[test]
fn sqlite_a_walk_of_wide_folders_answers_as_one_that_does_not_read_ahead() {
    wide(Store::sqlite("search-wide-sqlite"));
}

#[test]
fn postgresql_a_walk_of_wide_folders_answers_as_one_that_does_not_read_ahead() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("search_wide") {
        wide(store);
    }
}

/// Files enough for several windows, some read in more than one demand by
/// their size, and contents that more than one file has.
fn texts(source: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    for n in 0..1_400 {
        let text = match n {
            _ if n % 7 == 3 => "needle in every seventh\nand no more\n".to_owned(),
            _ if n % 5 == 2 => format!("plain {n}\n"),
            500..560 => format!("{n}\n{}needle {n}\n", "0123456789abcde\n".repeat(6_400)),
            _ => format!("first {n}\nneedle {n}\n"),
        };
        files.push((format!("/g{:02}/f{n:04}", n / 100), text));
    }
    for (path, text) in &files {
        let path = source.join(&path[1..]);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    files
}

/// Every matching line of `file.grep`, over pages of `size`.
fn matches(opened: &Opened, size: i64) -> Vec<(String, i64, String)> {
    let (mut all, mut resume) = (Vec::new(), Vec::new());
    loop {
        let mut fields = vec![
            ("branch", t("main")),
            path("/"),
            ("pattern", t("needle")),
            ("pageSize", SdkValue::Int(size)),
        ];
        fields.extend(
            resume
                .iter()
                .map(|(name, value): &(String, SdkValue)| (name.as_str(), value.clone())),
        );
        let reply = opened.call("file.grep", fields).unwrap();
        let Some(SdkValue::List(items)) = reply.get("items") else {
            panic!("items: {reply:?}");
        };
        all.extend(items.iter().map(|item| {
            let text = |name| item.get_text(name).unwrap().to_owned();
            (text("path"), item.get_int("line").unwrap(), text("text"))
        }));
        let Some(SdkValue::Map(next)) = reply.get("nextResume") else {
            return all;
        };
        let given = next.iter().filter(|(_, value)| *value != SdkValue::Null);
        resume = given
            .map(|(name, value)| {
                let (first, rest) = name.split_at(1);
                let name = format!("after{}{rest}", first.to_uppercase());
                (name, value.clone())
            })
            .collect();
    }
}

fn greps(mut store: Store) {
    let source = store.dir.join("source");
    let files = texts(&source);
    store.init(&source, &mut |_, _| {});
    let mut expected = Vec::new();
    for (path, text) in &files {
        for (n, line) in text.split_inclusive('\n').enumerate() {
            if line.contains("needle") {
                expected.push((path.clone(), n as i64 + 1, line.to_owned()));
            }
        }
    }
    let opened = store.open("greps");
    for size in [1000, 90] {
        assert_eq!(matches(&opened, size), expected, "pages of {size}");
    }
    opened.stop();
}

#[test]
fn sqlite_a_grep_that_reads_ahead_answers_as_one_that_does_not() {
    greps(Store::sqlite("grep-ahead-sqlite"));
}

#[test]
fn postgresql_a_grep_that_reads_ahead_answers_as_one_that_does_not() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("grep_ahead") {
        greps(store);
    }
}
