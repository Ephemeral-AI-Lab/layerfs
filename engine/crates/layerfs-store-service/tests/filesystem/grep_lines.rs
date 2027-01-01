//! On PostgreSQL `file.grep` searches the whole text of a small file once
//! before it goes through its lines (#412): a text that search leaves out has
//! no line that a search of each line alone finds, the reference here, and
//! `file.grep` answers what the reference does: for expressions about a line's
//! ends, word boundaries and characters that lie on two lines, for literals in
//! either case, and for texts whose lines end in LF, CRLF or a lone CR, that
//! hold a NUL or bytes that are not UTF-8, or that are the same. A literal
//! past 256 bytes is searched for in the lines alone.
use crate::support;

use layerfs_content::{file::FileView, AuthenticatedObjects};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::filesystem::{root, text::grep::Options};
use regex::RegexBuilder;
use std::fs;
use support::Fixture;

const FILES: &[(&str, &[u8])] = &[
    ("a-empty", b""),
    ("b-newlines", b"\n\n\n"),
    ("c-words", b"foo bar\nbar foo\nfoobar\n\nFOO\nb a\n"),
    ("d-no-final-lf", b"a\nb\nfoo"),
    ("e-crlf", b"foo\r\nbar\r\n\r\na\r\nb\r\n"),
    ("f-cr", b"foo\rbar\nbar\rfoo\r\n\r\n"),
    ("g-nul", b"foo\nba\0r\n"),
    ("h-bad", b"foo\nb\xffar\n"),
    ("i-unicode", "é foo\nfooé\n ünï \n漢字 b\n".as_bytes()),
    ("j-same", b"foo bar\nbar foo\nfoobar\n\nFOO\nb a\n"),
    ("k-same-nul", b"foo\nba\0r\n"),
    ("l-spaces", b"  \n\t\na  b\n a\nb \n"),
    ("m-long", &[b'a'; 600]),
];

/// Expressions, among them each a whole text can answer otherwise than its
/// lines do, were it searched wrongly.
const EXPRESSIONS: &[&str] = &[
    "foo",
    "^foo",
    "foo$",
    "^foo$",
    "^$",
    "^\\s*$",
    "^",
    "$",
    ".",
    ".*",
    "x*",
    "zzz",
    "\\bfoo\\b",
    "\\Boo",
    "\\b",
    "\\B",
    "a\\s+b",
    "a[^x]b",
    "a(?s:.)b",
    "(?s)o.b",
    "[^o]$",
    "\\Afoo",
    "foo\\z",
    "\\A$",
    "(?-m)^foo",
    "(?-m:foo$)",
    "(?-m)foo$",
    "(?i)foo",
    "(?i-m)foo$",
    "(?m)^bar",
    "(?x) f o o ",
    // Under `x` blanks and comments may stand between `(` and its flags.
    "(?x)( ?-m:^foo$)",
    "(?x)( ?-m: ^ foo $ )",
    "(?x)(\n?-m:^foo$)",
    "(?x)(#c\n?-m:^foo$)",
    "(?x)(?:( ?-m)^foo$)",
    "(?x) ( ?-m) ^foo$",
    "(?x:( ?-m:^foo$))",
    "(?ix)( ?-m:foo$)",
    "(?mx)(\t?s-m:^foo.bar$)",
    "(?x)( ?R:foo$)",
    "(?x) ( ?R) foo$",
    "(?P<a>(?x)( ?-m:^foo))",
    "(?x)( ?<a>^foo$)",
    "(?x)( ?P<a>^foo$)",
    "(?x)\\ A | ^foo$",
    "(?x) \\A foo",
    "(?x)[ ( ?-m ]foo",
    "(?x-m)^foo$",
    "(?-x)^foo$",
    "(?<x>^foo$)",
    "(?P<x>^foo)",
    "foo|bar",
    "(foo|b)$",
    "\\r",
    "o\\r$",
    "(?R)foo$",
    "é",
    "\\w+é",
    "^\\p{L}+ b$",
    "\\n",
    "o\\nb",
    "(?P<name>fo)o$",
    "\\(?-m",
    "\\(?x",
    "[(?-m)]foo",
    "\\\\A|foo$",
    "\\b{end}$",
];
const LITERALS: &[&str] = &[
    "foo",
    "FOO",
    "Foo B",
    "b a",
    "é",
    "ü",
    "a.b",
    "(",
    "zzz",
    "\r",
    "o\nb",
    as_text(&[b'A'; 256]),
    as_text(&[b'A'; 257]),
];

const fn as_text(bytes: &[u8]) -> &str {
    match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => panic!(),
    }
}

type Line = (String, i64, String, bool);

/// The lines a search of each line alone answers, and the files it skips.
fn reference(matched: &dyn Fn(&str) -> bool, before: usize, after: usize) -> (Vec<Line>, i64) {
    let (mut found, mut skipped) = (Vec::new(), 0);
    for (name, bytes) in FILES {
        let text = match std::str::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => text,
            _ => {
                skipped += 1;
                continue;
            }
        };
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let hits: Vec<usize> = (0..lines.len()).filter(|n| matched(lines[*n])).collect();
        for (n, line) in lines.iter().enumerate() {
            if hits
                .iter()
                .any(|hit| n + before >= *hit && n <= hit + after)
            {
                let context = !hits.contains(&n);
                let path = format!("/{name}");
                found.push((path, n as i64 + 1, (*line).to_owned(), context));
            }
        }
    }
    (found, skipped)
}

fn grep(fixture: &Fixture, fields: &[(&'static str, SdkValue)]) -> SdkValue {
    let mut all = vec![
        ("branch", SdkValue::text("main")),
        ("pageSize", SdkValue::Int(1000)),
    ];
    all.extend_from_slice(fields);
    let reply = fixture.call("file.grep", all);
    assert!(!reply.get_bool("hasMore"), "{fields:?}");
    reply
}

fn check(fixture: &Fixture, fields: Vec<(&'static str, SdkValue)>, matched: &dyn Fn(&str) -> bool) {
    let with = |more: &[(&'static str, SdkValue)]| grep(fixture, &[&fields[..], more].concat());
    let line = |item: &SdkValue| {
        let text = |name| item.get_text(name).unwrap().to_owned();
        let n = item.get_int("line").unwrap();
        (text("path"), n, text("text"), item.get_bool("context"))
    };
    for (before, after) in [(0, 0), (1, 2)] {
        let mut context = Vec::new();
        if before + after > 0 {
            context.push(("before", SdkValue::Int(before as i64)));
            context.push(("after", SdkValue::Int(after as i64)));
        }
        let reply = with(&context);
        let (lines, skipped) = reference(matched, before, after);
        let found: Vec<Line> = support::items(&reply).iter().map(line).collect();
        assert_eq!(found, lines, "{fields:?} {before} {after}");
        assert_eq!(reply.get_int("skipped"), Some(skipped), "{fields:?}");
    }
    let mut counts: Vec<(String, i64)> = Vec::new();
    for (path, ..) in reference(matched, 0, 0).0 {
        match counts.last_mut() {
            Some((last, count)) if *last == path => *count += 1,
            _ => counts.push((path, 1)),
        }
    }
    let reply = with(&[("count", SdkValue::Bool(true))]);
    let found = support::items(&reply).iter();
    let found: Vec<(String, i64)> = found
        .map(|item| {
            let path = item.get_text("path").unwrap().to_owned();
            (path, item.get_int("count").unwrap())
        })
        .collect();
    assert_eq!(found, counts, "{fields:?} count");
    let reply = with(&[("filesOnly", SdkValue::Bool(true))]);
    let named: Vec<&str> = counts.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(support::paths(&reply), named, "{fields:?} files");
}

/// The files' whole texts, as a search has them at hand.
fn views(fixture: &Fixture) -> Vec<FileView> {
    let stack =
        layerfs_store_service::lookup::project(&fixture.service.store, "installed").unwrap();
    let (reader, snap) = root::open(&fixture.service.store, &stack, "main").unwrap();
    let view = |(name, _): &(&str, &[u8])| {
        let entry = root::lookup(reader.as_ref(), &snap.tree, &format!("/{name}"));
        let id = entry.unwrap().unwrap().value.content_root;
        FileView::from_canonical(id, reader.read_canonical(id).unwrap()).unwrap()
    };
    FILES.iter().map(view).collect()
}

/// How many texts one search leaves out: none that has a matching line.
fn left_out(
    views: &[FileView],
    fields: &[(&'static str, SdkValue)],
    matched: &dyn Fn(&str) -> bool,
) -> usize {
    let named = |(name, value): &(&str, SdkValue)| ((*name).to_owned(), value.clone());
    let args = SdkValue::Map(fields.iter().map(named).collect());
    let of = |whole| Options::of(&args, args.get_text("pattern").unwrap(), whole).unwrap();
    let (options, lines) = (of(true), of(false));
    let mut left = 0;
    for ((name, bytes), view) in FILES.iter().zip(views) {
        assert!(!lines.absent(Some(view)), "{name} {fields:?}");
        if options.absent(Some(view)) {
            let text = std::str::from_utf8(bytes).unwrap();
            let found = text.split_inclusive('\n').any(matched);
            assert!(!found && !bytes.contains(&0), "{name} {fields:?}");
            left += 1;
        }
    }
    left
}

#[test]
fn a_search_of_whole_texts_answers_as_one_of_their_lines() {
    let fixture = Fixture::new("sdk-grep-lines", |source| {
        for (name, bytes) in FILES {
            fs::write(source.join(name), bytes).unwrap();
        }
        FILES.len()
    });
    let (views, mut left) = (views(&fixture), 0);
    for (pattern, fold) in EXPRESSIONS.iter().flat_map(|p| [(p, false), (p, true)]) {
        let alone = RegexBuilder::new(pattern).case_insensitive(fold).build();
        let alone = alone.unwrap();
        let fields = vec![
            ("pattern", SdkValue::text(*pattern)),
            ("extended", SdkValue::Bool(true)),
            ("ignoreCase", SdkValue::Bool(fold)),
        ];
        let matched = |line: &str| {
            let line = line.strip_suffix('\n').unwrap_or(line);
            alone.is_match(line.strip_suffix('\r').unwrap_or(line))
        };
        left += left_out(&views, &fields, &matched);
        check(&fixture, fields, &matched);
    }
    assert!(left > 100, "one search left out {left} texts only");
    for (pattern, fold) in LITERALS.iter().flat_map(|p| [(p, false), (p, true)]) {
        let fields = vec![
            ("pattern", SdkValue::text(*pattern)),
            ("ignoreCase", SdkValue::Bool(fold)),
        ];
        let matched = |line: &str| match fold {
            true => line
                .to_ascii_lowercase()
                .contains(&pattern.to_ascii_lowercase()),
            false => line.contains(*pattern),
        };
        let left = left_out(&views, &fields, &matched);
        // Whole::Fixed / Whole::FixedFold lift the old 256 B regex cliff (H002/H005).
        assert!(left > 0, "{fields:?}");
        check(&fixture, fields, &matched);
    }
    fixture.cleanup();
}
