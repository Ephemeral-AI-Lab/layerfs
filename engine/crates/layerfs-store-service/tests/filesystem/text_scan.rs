//! `file.grep` and the saved-file reader preserve the window-at-a-time scan's results
//! (#354, #352 F-035). The SDK read adds an immutable header and can stop earlier
//! to fit that complete response, while preserving exact prefixes and line continuity.
//! The whole-buffer scan reads blocks of 16 windows and searches
//! a block at once; its lines, Binary skips, truncation and stops are checked
//! against that scan, kept here as the reference, on files built to put a NUL,
//! invalid UTF-8, a character, a match or a long line on every window and
//! block boundary.
use crate::support;

use layerfs_content::file::cdc::MAXIMUM_CHUNK_BYTES;
use layerfs_history::LayerStackId;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::filesystem::{facts::value_bytes, root, text::search};
use std::fs;
use support::Fixture;

const WINDOW: usize = 16 * 1024;
const BLOCK: usize = 16 * WINDOW;
const BUDGET: usize = 48 * 1024;

#[test]
fn resumed_match_page_stops_within_the_first_delivery_and_one_chunk() {
    let line = b"match\n";
    let fixture = Fixture::new("sdk-resumed-first-delivery", |source| {
        fs::write(source.join("hits.txt"), line.repeat(100_000)).unwrap();
        1
    });
    let store = &fixture.service.store;
    let stack = store
        .history()
        .layer_stack(LayerStackId::from_authority([23; 16]))
        .unwrap()
        .unwrap();
    let reader = store.ports(stack.scope);
    let snap = root::resolve(store, &stack, &reader, "main").unwrap();
    let entry = root::lookup(reader.as_ref(), &snap.tree, "/hits.txt")
        .unwrap()
        .unwrap();
    let start = 1001;
    let offset = (start - 1) * line.len() as u64;
    let scan = search::matches_bounded_from(
        reader.as_ref(),
        &entry,
        None,
        line.len(),
        "match",
        false,
        offset,
        start,
        u64::MAX,
        |n, hit| {
            assert_eq!(n, start);
            assert_eq!(hit.text.as_bytes(), line);
            assert_eq!(hit.end_offset, offset + line.len() as u64);
            Ok(false)
        },
    )
    .unwrap();
    assert!(scan.bytes >= line.len() as u64);
    assert!(
        scan.bytes <= (2 * WINDOW + MAXIMUM_CHUNK_BYTES) as u64,
        "{} logical bytes were delivered for one resumed match",
        scan.bytes,
    );
    drop(reader);
    fixture.cleanup();
}

/// The window-at-a-time scan before #354, over the file's bytes.
fn reference(
    bytes: &[u8],
    prefix: usize,
    pattern: &[u8],
    mut visit: impl FnMut(u64, &str, u64, bool, bool) -> bool,
) -> Result<(), ()> {
    let mut failure = vec![0; pattern.len()];
    for i in 1..pattern.len() {
        let mut j = failure[i - 1];
        while j > 0 && pattern[i] != pattern[j] {
            j = failure[j - 1];
        }
        if pattern[i] == pattern[j] {
            j += 1;
        }
        failure[i] = j;
    }
    let (mut offset, mut number, mut length) = (0, 1, 0usize);
    let (mut shown, mut utf8) = (Vec::new(), Vec::new());
    let (mut matched, mut state) = (pattern.is_empty(), 0);
    let mut emit = |number: u64, shown: &mut Vec<u8>, length: usize, matched: bool| {
        let end = std::str::from_utf8(shown).map_or_else(|e| e.valid_up_to(), |_| shown.len());
        let text = std::str::from_utf8(&shown[..end]).unwrap().to_owned();
        shown.clear();
        visit(number, &text, length as u64, end < length, matched)
    };
    while offset < bytes.len() {
        let end = bytes.len().min(offset + WINDOW);
        let window = &bytes[offset..end];
        utf8.extend_from_slice(window);
        if utf8.contains(&0) {
            return Err(());
        }
        let valid = match std::str::from_utf8(&utf8) {
            Ok(_) => utf8.len(),
            Err(e) if e.error_len().is_none() && end < bytes.len() => e.valid_up_to(),
            Err(_) => return Err(()),
        };
        utf8.drain(..valid);
        for &byte in window {
            length += 1;
            if shown.len() < prefix {
                shown.push(byte);
            }
            if !matched && !pattern.is_empty() {
                while state > 0 && byte != pattern[state] {
                    state = failure[state - 1];
                }
                if byte == pattern[state] {
                    state += 1;
                }
                if state == pattern.len() {
                    matched = true;
                }
            }
            if byte == b'\n' {
                if !emit(number, &mut shown, length, matched) {
                    return Ok(());
                }
                number += 1;
                length = 0;
                state = 0;
                matched = pattern.is_empty();
            }
        }
        offset = end;
    }
    if length > 0 {
        emit(number, &mut shown, length, matched);
    }
    Ok(())
}

/// One grep item as the reply carries it.
type Item = (String, i64, String, bool);

/// The reference grep over files in walk order: items, skipped, more.
/// Each match is charged its answered size and, while it may end the page,
/// the cursor naming its file and `root`, against the page's `room`.
fn reference_grep(
    files: &[(String, Vec<u8>)],
    pattern: &str,
    limit: usize,
    (room, root): (usize, &str),
) -> (Vec<Item>, i64, bool) {
    let (mut items, mut spent, mut more, mut skipped) = (Vec::new(), 0, false, 0);
    for (path, bytes) in files {
        let scan = reference(
            bytes,
            1024,
            pattern.as_bytes(),
            |n, text, _, truncated, matched| {
                if !matched {
                    return true;
                }
                let cost = value_bytes(&SdkValue::map([
                    ("path", SdkValue::text(path)),
                    ("line", SdkValue::Int(n as i64)),
                    ("text", SdkValue::text(text)),
                    ("lineTruncated", SdkValue::Bool(truncated)),
                ])) + 1;
                let cursor =
                    value_bytes(&SdkValue::text(path)) + value_bytes(&SdkValue::text(root));
                if items.len() == limit || spent + cost + cursor > room {
                    more = true;
                    return false;
                }
                spent += cost;
                items.push((path.clone(), n as i64, text.to_owned(), truncated));
                true
            },
        );
        skipped += scan.is_err() as i64;
        if more {
            break;
        }
    }
    (items, skipped, more)
}

/// The reference read: text, last line, truncation, next line, or Binary.
fn reference_read(
    bytes: &[u8],
    start: u64,
    end: Option<u64>,
) -> Option<(String, Option<u64>, bool, Option<u64>)> {
    let requested = end.unwrap_or(9_007_199_254_740_991);
    let end = requested.min(start + 1999);
    let (mut content, mut next, mut clipped, mut last) = (String::new(), None, false, None);
    // a line past the asked end is the next line of a read that is whole
    let mut asked = false;
    reference(bytes, BUDGET, b"", |n, text, _, truncated, _| {
        if n < start {
            return true;
        }
        if n > requested {
            (next, asked) = (Some(n), true);
            return false;
        }
        if n > end || (!content.is_empty() && content.len() + text.len() > BUDGET) {
            next = Some(n);
            return false;
        }
        clipped |= truncated;
        last = Some(n);
        content.push_str(text);
        true
    })
    .ok()?;
    Some((content, last, clipped || (next.is_some() && !asked), next))
}

/// Lines of `width` bytes, each with `TOKEN` somewhere, to `size` bytes.
fn lines(size: usize, width: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size);
    let mut n = 0usize;
    while out.len() < size {
        let mut line = format!("{n:07} ");
        if n % 3 == 0 {
            line.push_str("TOKEN ");
        }
        while line.len() + 1 < width {
            line.push(if n % 5 == 0 { 'é' } else { 'x' });
        }
        while line.len() + 1 > width {
            line.pop();
        }
        line.push('\n');
        out.extend_from_slice(line.as_bytes());
        n += 1;
    }
    out.truncate(size);
    out
}

/// `bytes` with `insert` written over it at `at`.
fn put(mut bytes: Vec<u8>, at: usize, insert: &[u8]) -> Vec<u8> {
    bytes[at..at + insert.len()].copy_from_slice(insert);
    bytes
}

fn files() -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    // Window and block edges, and the last byte of the window after the first
    // block, which a part handed on early would have passed.
    let edges = [
        0,
        1,
        WINDOW - 2,
        WINDOW - 1,
        WINDOW,
        WINDOW + 1,
        3 * WINDOW - 1,
        BLOCK - 2,
        BLOCK - 1,
        BLOCK,
        BLOCK + 3,
        BLOCK + WINDOW - 2,
        BLOCK + WINDOW - 1,
        300_000,
    ];
    for at in edges {
        files.push((format!("nul-{at:06}"), put(lines(310_000, 61), at, b"\0")));
        for (name, bad) in [
            ("lone", &b"\x80"[..]),
            ("cut", b"\xE2\x82A"),
            ("short", b"\xF0\x9F\x98\n"),
            ("ff", b"\xFF"),
        ] {
            files.push((
                format!("bad-{name}-{at:06}"),
                put(lines(310_000, 47), at, bad),
            ));
        }
        // A valid character and a match laid across the boundary.
        files.push((
            format!("char-{at:06}"),
            put(lines(310_000, 53), at.saturating_sub(2), "😀".as_bytes()),
        ));
        files.push((
            format!("match-{at:06}"),
            put(lines(310_000, 4099), at.saturating_sub(3), b"TOKEN"),
        ));
    }
    // A part is handed on where the read pass's chunks reach a block; a NUL
    // just past that point, in the same window, must still fail the window.
    for at in (0..32).map(|k| BLOCK + 1000 + k * 1500) {
        files.push((
            format!("nul-sweep-{at:06}"),
            put(lines(310_000, 61), at, b"\0"),
        ));
    }
    for at in [
        2 * BLOCK - 1,
        2 * BLOCK + WINDOW - 1,
        2 * BLOCK + 2 * WINDOW - 1,
    ] {
        files.push((
            format!("nul-big-{at:06}"),
            put(lines(700_000, 61), at, b"\0"),
        ));
    }
    files.push((
        "cut-at-end".into(),
        [lines(300_000, 40), b"\xE2\x82".to_vec()].concat(),
    ));
    files.push(("cut-at-end-small".into(), b"TOKEN \xE2\x82".to_vec()));
    let mut long = vec![b'y'; 600_000];
    long[BLOCK - 2..BLOCK + 3].copy_from_slice(b"TOKEN");
    long.extend_from_slice("é\nTOKEN\n".as_bytes());
    files.push(("long-line".into(), long));
    for width in [1023, 1024, 1025, 1026, 49_151, 49_152, 49_153] {
        let mut line = vec![b'z'; width - 1];
        line[width / 2..width / 2 + 5].copy_from_slice(b"TOKEN");
        let cut = 1022.min(width - 3);
        line[cut..cut + 2].copy_from_slice("é".as_bytes());
        line.push(b'\n');
        files.push((format!("width-{width:06}"), line.repeat(3)));
    }
    files.push(("empty".into(), Vec::new()));
    files.push(("newlines".into(), b"\n\n\n".to_vec()));
    files.push(("no-final-lf".into(), b"a TOKEN\nb TOKEN".to_vec()));
    files.push(("small".into(), "é😀€ TOKEN\nTOKEN\n€ TOKEN\n".into()));
    files.push(("many".into(), lines(600_000, 30)));
    let duplicate = lines(70_000, 33);
    for name in ["dup-a", "dup-b", "dup-c"] {
        files.push((name.into(), duplicate.clone()));
    }
    files.push(("dup-bin-a".into(), put(lines(70_000, 33), 40_000, b"\0")));
    files.push(("dup-bin-b".into(), put(lines(70_000, 33), 40_000, b"\0")));
    files.sort();
    files
}

fn text(value: &SdkValue, key: &str) -> String {
    match value.get(key) {
        Some(SdkValue::Text(text)) => text.clone(),
        other => panic!("{key}: {other:?}"),
    }
}

fn int(value: &SdkValue, key: &str) -> Option<u64> {
    match value.get(key) {
        Some(SdkValue::Int(n)) => Some(*n as u64),
        _ => None,
    }
}

fn boolean(value: &SdkValue, key: &str) -> bool {
    matches!(value.get(key), Some(SdkValue::Bool(true)))
}

/// The page's items, skipped files and whether it says more, with the room
/// its answer header leaves items and cursor.
fn grep(
    fixture: &Fixture,
    path: &str,
    pattern: &str,
    limit: i64,
) -> ((Vec<Item>, i64, bool), usize) {
    let reply = fixture.call(
        "file.grep",
        vec![
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text(pattern)),
            ("path", SdkValue::text(path)),
            ("pageSize", SdkValue::Int(limit)),
        ],
    );
    let Some(SdkValue::List(items)) = reply.get("items") else {
        panic!("grep items");
    };
    let items = items
        .iter()
        .map(|item| {
            (
                text(item, "path"),
                int(item, "line").unwrap() as i64,
                text(item, "text"),
                boolean(item, "lineTruncated"),
            )
        })
        .collect();
    let skipped = int(&reply, "skipped").unwrap() as i64;
    let header = ["kind", "snapshot", "root", "path"]
        .map(|field| (field, SdkValue::text(text(&reply, field))));
    let room = layerfs_store_service::filesystem::tree::positional::grep_room(header.to_vec());
    ((items, skipped, boolean(&reply, "hasMore")), room)
}

fn read_shape(reply: &SdkValue) -> (String, Option<u64>, bool, Option<u64>) {
    (
        text(reply, "text"),
        int(reply, "endLine"),
        boolean(reply, "truncated"),
        int(reply, "nextLine"),
    )
}

/// Validate the public bounded window without duplicating its clipping algorithm.
fn assert_pinned_window(reply: &SdkValue, raw: &SdkValue, at: &SdkValue, start: u64) {
    assert_eq!(reply.get("at"), Some(at));
    assert!(value_bytes(reply) <= BUDGET);
    let SdkValue::Map(mut complete) = raw.clone() else {
        panic!("nonmap saved read")
    };
    complete.push(("at".into(), at.clone()));
    let proof = reply.get_text("nextOffsetProof");
    if reply.get_int("nextOffset").is_some() {
        assert!(proof
            .is_some_and(|tag| { tag.len() == 64 && tag.bytes().all(|c| c.is_ascii_hexdigit()) }));
    } else {
        assert_eq!(reply.get("nextOffsetProof"), None);
    }
    let has_offset = raw.get_int("nextOffset").is_some();
    let mut whole = SdkValue::Map(complete);
    let proof_field = SdkValue::map([("nextOffsetProof", SdkValue::text("0".repeat(64)))]);
    let reserve = if has_offset {
        value_bytes(&proof_field) - value_bytes(&SdkValue::Map(Vec::new()))
    } else {
        0
    };
    if value_bytes(&whole) + reserve <= BUDGET {
        if has_offset {
            let SdkValue::Map(fields) = &mut whole else {
                unreachable!()
            };
            fields.push(("nextOffsetProof".into(), SdkValue::text(proof.unwrap())));
        }
        assert_eq!(reply, &whole, "a complete fitting read must not be clipped");
        return;
    }
    let shown = reply.get_text("text").unwrap();
    let full = raw.get_text("text").unwrap();
    assert!(
        full.starts_with(shown),
        "public window must be an exact raw prefix"
    );
    assert!(!shown.is_empty() && shown.len() < full.len());
    assert!(reply.get_bool("truncated"));
    let count = shown.split_inclusive('\n').count() as u64;
    assert_eq!(int(reply, "endLine"), Some(start + count - 1));
    assert_eq!(int(reply, "nextLine"), Some(start + count));
    if !shown.ends_with('\n') {
        assert!(reply.get_bool("lineTruncated"));
    } else {
        // Whole-line rounding can leave a line's worth plus small metadata slack.
        let next = full[shown.len()..].split_inclusive('\n').next().unwrap();
        assert!(
            value_bytes(reply) + value_bytes(&SdkValue::text(next)) + 512 > BUDGET,
            "public read stopped unnecessarily far before its reply budget"
        );
    }
}

#[test]
fn grep_and_read_give_the_window_scan_results() {
    let files = files();
    let fixture = Fixture::new("sdk-text-scan", |source| {
        for (name, bytes) in &files {
            std::fs::write(source.join(name), bytes).unwrap();
        }
        files.len()
    });
    let rooted: Vec<(String, Vec<u8>)> = files
        .iter()
        .map(|(name, bytes)| (format!("/{name}"), bytes.clone()))
        .collect();
    // `00043`, `00044` and `00086` match only lines 4300-4499 and 8600-8699:
    // in 61-byte lines, the bytes around the first and second blocks' ends,
    // past where a full page stops.
    let late = ["TOKEN", "TOKEN\n", "😀", "00043", "00044", "00086"];
    for pattern in [
        "TOKEN",
        "TOKEN\n",
        "N\nT",
        "é",
        "😀",
        "\n",
        "x",
        "€ TOKEN",
        "NEVER",
        "00043",
        "00044",
        "00086",
    ] {
        for limit in [1000, 7] {
            let (page, room) = grep(&fixture, "/", pattern, limit);
            assert_eq!(
                page,
                reference_grep(&rooted, pattern, limit as usize, (room, "/")),
                "grep / {pattern:?} {limit}"
            );
        }
        for file in rooted.iter().filter(|_| late.contains(&pattern)) {
            let (page, room) = grep(&fixture, &file.0, pattern, 1000);
            assert_eq!(
                page,
                reference_grep(std::slice::from_ref(file), pattern, 1000, (room, &file.0)),
                "grep {} {pattern:?}",
                file.0
            );
        }
    }
    let stack =
        layerfs_store_service::lookup::project(&fixture.service.store, "installed").unwrap();
    let (reader, snap) =
        layerfs_store_service::filesystem::root::open(&fixture.service.store, &stack, "main")
            .unwrap();
    let at = layerfs_store_service::history::saved::reference(&fixture.service.store, snap.node)
        .unwrap();
    for (path, bytes) in &rooted {
        for (start, end) in [
            (1, None),
            (2, Some(3)),
            (5, Some(9000)),
            (2001, None),
            (4200, None),
            (4290, Some(4400)),
            (7000, None),
        ] {
            let mut fields = vec![
                ("branch", SdkValue::text("main")),
                ("path", SdkValue::text(path.as_str())),
                ("startLine", SdkValue::Int(start as i64)),
            ];
            if let Some(end) = end {
                fields.push(("endLine", SdkValue::Int(end as i64)));
            }
            let public = fixture.try_call("file.read", fields);
            // The call's caches and its one path lookup, as `file.read` makes
            // them (#818 R3).
            let cached = layerfs_store_service::filesystem::cache::Cached::new(&reader).unwrap();
            let entry =
                layerfs_store_service::filesystem::root::lookup(&cached, &snap.tree, path).unwrap();
            let got = layerfs_store_service::filesystem::tree::positional::read(
                &cached,
                &snap,
                path,
                entry,
                Ok(start),
                Ok(end.unwrap_or(9_007_199_254_740_991)),
                None,
                false,
            );
            match (&public, &got) {
                (Ok(public), Ok(raw)) => assert_pinned_window(public, raw, &at, start),
                (Err(public), Err(raw)) => {
                    assert_eq!(public, raw, "SDK must preserve exact Binary/UTF8 refusals")
                }
                other => panic!("public/core read outcomes differ: {other:?}"),
            }
            let got = got.map(|reply| read_shape(&reply));
            let want = reference_read(bytes, start, end);
            match (got, want) {
                (Ok(got), Some(want)) => assert_eq!(got, want, "read {path} {start} {end:?}"),
                (Err(refusal), None) => assert_eq!(refusal.code, "Binary", "read {path}"),
                (got, want) => panic!(
                    "read {path} {start} {end:?}: {:?} against {:?}",
                    got.map(|g| g.1),
                    want.map(|w| w.1)
                ),
            }
        }
    }
}

#[test]
fn pinned_public_windows_reconstruct_utf8_without_line_gaps() {
    use std::fmt::Write;
    let content = (0..10_000).fold(String::new(), |mut text, n| {
        writeln!(
            text,
            "{n:05} é😀 \"quoted\" \\ payload repeated on each line"
        )
        .unwrap();
        text
    });
    let fixture = Fixture::new("sdk-pinned-window-continuity", |source| {
        std::fs::write(source.join("text"), &content).unwrap();
        1
    });
    let (mut start, mut joined, mut pin) = (1u64, String::new(), None::<String>);
    let mut ended = false;
    for _ in 0..100 {
        let mut args = vec![
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/text")),
            ("startLine", SdkValue::Int(start as i64)),
        ];
        if let Some(pin) = pin.as_deref() {
            args.push(("commit", SdkValue::text(pin)));
        }
        let reply = fixture.call("file.read", args);
        let reference = reply.get("at").unwrap().get_text("id").unwrap();
        match &pin {
            Some(pin) => assert_eq!(pin, reference),
            None => pin = Some(reference.to_owned()),
        }
        assert!(layerfs_store_service::filesystem::facts::value_bytes(&reply) <= BUDGET);
        assert!(
            !reply.get_bool("lineTruncated"),
            "short source lines must remain whole"
        );
        let shown = reply.get_text("text").unwrap();
        let count = shown.split_inclusive('\n').count() as u64;
        assert!(count > 0);
        assert_eq!(int(&reply, "endLine"), Some(start + count - 1));
        joined.push_str(shown);
        match int(&reply, "nextLine") {
            Some(next) => {
                assert_eq!(next, start + count);
                assert!(next > start);
                start = next;
            }
            None => {
                ended = true;
                break;
            }
        }
    }
    assert!(ended, "bounded public read did not finish in 100 windows");
    assert_eq!(
        joined, content,
        "windows must neither skip nor duplicate source lines"
    );
    fixture.cleanup();
}
