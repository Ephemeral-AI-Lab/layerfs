//! A text scan reads a file's root once, whatever its size, and a size needs
//! no payload (#352 range 002: grep re-read each file's root, and its delta
//! chain, for its size and again for every 16 KiB window).
use crate::support;

use layerfs_protocol::sdk::SdkValue;
use std::fmt::Write;
use std::fs;
use support::{write, Fixture, Work};

fn text(lines: usize, seed: &str) -> String {
    let mut out = String::new();
    for n in 0..lines {
        writeln!(out, "{seed} line {n:06} of a scanned file").unwrap();
    }
    out
}

fn grep(fixture: &Fixture, path: &str) -> Work {
    let call = || {
        fixture.call(
            "file.grep",
            vec![
                ("branch", SdkValue::text("edited")),
                ("pattern", SdkValue::text("NEVER_PRESENT")),
                ("path", SdkValue::text(path)),
            ],
        )
    };
    let before = fixture.work();
    let found = call();
    assert!(matches!(found.get("items"), Some(SdkValue::List(items)) if items.is_empty()));
    fixture.since(before)
}

#[test]
fn grep_reads_each_root_once_whatever_its_size() {
    let fixture = Fixture::new("sdk-grep-reads", |source| {
        fs::write(source.join("small.txt"), text(20, "small")).unwrap();
        fs::write(source.join("large.txt"), text(2800, "large")).unwrap();
        2
    });
    fixture.fork("edited");
    // Edits give both files the same short delta chain.
    for round in 0..3 {
        fixture.apply(
            "edited",
            vec![
                write("/small.txt", text(20, &format!("small {round}"))),
                write("/large.txt", text(2800, &format!("large {round}"))),
            ],
        );
    }
    let small = grep(&fixture, "/small.txt");
    let large = grep(&fixture, "/large.txt");
    println!("SDK_GREP_READS small={small:?} large={large:?} large_bytes={} profile=Normal cache=uncontrolled diagnostic_count_gate=true", text(2800, "large 2").len());
    assert!(text(2800, "large 2").len() > 6 * 16384 && text(2800, "large 2").len() < 131072);
    assert_eq!(
        (small.object_batches, small.object_ids),
        (large.object_batches, large.object_ids),
        "a larger whole-file root is read once per window: small {small:?}, large {large:?}"
    );
    fixture.cleanup();
}

#[test]
fn grep_in_file_offset_resume_reads_bounded_chunks_and_supports_legacy_after_skip() {
    let fixture = Fixture::new("sdk-grep-offset-resume", |source| {
        // Build a ~2 MiB chunked file with sparse matches across its length.
        let mut body = String::with_capacity(2 * 1024 * 1024);
        for n in 1..=40_000 {
            if n % 4_000 == 0 {
                writeln!(body, "needle match at line {n:06} padding 0123456789abcdef").unwrap();
            } else {
                writeln!(body, "filler entry at line {n:06} padding 0123456789abcdef").unwrap();
            }
        }
        fs::write(source.join("big.log"), &body).unwrap();
        fs::write(source.join("zzz.log"), "needle in zzz\n").unwrap();
        2
    });

    // Page through big.log + zzz.log 1 match per page using nextResume.
    let mut cursor: Option<SdkValue> = None;
    let mut works = Vec::new();
    let mut lines_seen = Vec::new();
    let mut saw_done = false;
    for _ in 0..32 {
        let mut args = vec![
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text("needle")),
            ("pageSize", SdkValue::Int(1)),
        ];
        if let Some(resume) = &cursor {
            if let Some(p) = resume.get_text("path") {
                args.push(("afterPath", SdkValue::text(p)));
            }
            if let Some(r) = resume.get_text("root") {
                args.push(("afterRoot", SdkValue::text(r)));
            }
            if let Some(off) = resume.get_int("offset") {
                args.push(("afterOffset", SdkValue::Int(off)));
            }
            if let Some(ln) = resume.get_int("line") {
                args.push(("afterLine", SdkValue::Int(ln)));
            }
            if let Some(f) = resume.get_int("following") {
                args.push(("afterFollowing", SdkValue::Int(f)));
            }
            if let Some(proof) = resume.get_text("proof") {
                args.push(("afterProof", SdkValue::text(proof)));
            }
            if resume.get_bool("done") {
                saw_done = true;
                args.push(("afterDone", SdkValue::Bool(true)));
            }
            if let Some(s) = resume.get_int("skipped") {
                args.push(("afterSkipped", SdkValue::Int(s)));
            }
        }
        let before = fixture.work();
        let page = fixture.call("file.grep", args);
        works.push(fixture.since(before));
        let Some(SdkValue::List(items)) = page.get("items") else {
            panic!("missing items: {page:?}");
        };
        assert_eq!(items.len(), 1);
        lines_seen.push((
            items[0].get_text("path").unwrap().to_owned(),
            items[0].get_int("line").unwrap(),
        ));
        match page.get("nextResume") {
            Some(SdkValue::Map(_)) => cursor = page.get("nextResume").cloned(),
            _ => break,
        }
    }
    assert_eq!(lines_seen.len(), 11, "{lines_seen:?}");
    assert_eq!(lines_seen[0], ("/big.log".to_owned(), 4_000));
    assert_eq!(lines_seen[9], ("/big.log".to_owned(), 40_000));
    assert_eq!(lines_seen[10], ("/zzz.log".to_owned(), 1));
    assert!(
        saw_done,
        "transition from finished /big.log to /zzz.log must emit done=true"
    );
    // Last page inside /big.log (index 9) must read roughly the same bounded
    // number of objects as the first page (index 0), never scaling linearly
    // with the whole file.
    assert!(
        works[9].object_ids <= works[0].object_ids * 2 + 4,
        "expected O(page) object reads on last in-file page: first={:?}, last={:?}",
        works[0],
        works[9]
    );
    // Legacy afterSkip resume remains backward compatible.
    let legacy = fixture.call(
        "file.grep",
        vec![
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text("needle")),
            ("pageSize", SdkValue::Int(1)),
            ("afterPath", SdkValue::text("/big.log")),
            ("afterSkip", SdkValue::Int(2)),
        ],
    );
    let Some(SdkValue::List(items)) = legacy.get("items") else {
        panic!("missing items: {legacy:?}");
    };
    assert_eq!(items[0].get_int("line"), Some(12_000));
    fixture.cleanup();
}

#[test]
fn grep_rejects_unproven_and_mismatched_byte_resume() {
    let fixture = Fixture::new("sdk-grep-resume-proof", |source| {
        fs::write(source.join("bad.txt"), b"abc\0\nneedle suffix\n").unwrap();
        fs::write(source.join("text.txt"), b"needle one\nneedle two\n").unwrap();
        2
    });
    let request = vec![
        ("branch", SdkValue::text("main")),
        ("pattern", SdkValue::text("needle")),
        ("path", SdkValue::text("/text.txt")),
        ("pageSize", SdkValue::Int(1)),
    ];
    let first = fixture.call("file.grep", request.clone());
    let raw = vec![
        ("branch", SdkValue::text("main")),
        ("pattern", SdkValue::text("needle")),
        ("path", SdkValue::text("/bad.txt")),
        ("afterPath", SdkValue::text("/bad.txt")),
        ("afterOffset", SdkValue::Int(5)),
        ("afterLine", SdkValue::Int(2)),
    ];
    assert_eq!(
        fixture.try_call("file.grep", raw).unwrap_err().code,
        "InvalidInput"
    );
    let resume = first.get("nextResume").unwrap();
    let proof = resume.get_text("proof").unwrap();
    let mut next = request;
    next.extend([
        (
            "afterPath",
            SdkValue::text(resume.get_text("path").unwrap()),
        ),
        (
            "afterRoot",
            SdkValue::text(resume.get_text("root").unwrap()),
        ),
        (
            "afterOffset",
            SdkValue::Int(resume.get_int("offset").unwrap()),
        ),
        ("afterLine", SdkValue::Int(3)),
        ("afterProof", SdkValue::text(proof)),
    ]);
    assert_eq!(
        fixture.try_call("file.grep", next).unwrap_err().code,
        "InvalidInput"
    );
    fixture.cleanup();
}

#[test]
fn read_start_offset_validates_pin_and_proof_and_reads_bounded_chunks() {
    let fixture = Fixture::new("sdk-read-offset-resume", |source| {
        let mut body = String::with_capacity(2 * 1024 * 1024);
        for n in 1..=35_000 {
            writeln!(body, "read line {n:06} payload 0123456789abcdef0123456789").unwrap();
        }
        fs::write(source.join("big.txt"), &body).unwrap();
        1
    });

    // Page through the entire ~1.8 MiB file using startOffset / nextOffset.
    let first_before = fixture.work();
    let first = fixture.call(
        "file.read",
        vec![
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/big.txt")),
            ("startLine", SdkValue::Int(1)),
            ("endLine", SdkValue::Int(9_007_199_254_740_991)),
        ],
    );
    let first_work = fixture.since(first_before);
    let pin = first
        .get("at")
        .and_then(|at| at.get_text("id"))
        .expect("at.id")
        .to_owned();
    let mut assembled = first.get_text("text").unwrap().to_owned();
    let mut next_line = first.get_int("nextLine");
    let mut next_offset = first.get_int("nextOffset");
    let mut next_proof = first.get_text("nextOffsetProof").map(str::to_owned);
    assert!(next_line.is_some() && next_offset.is_some());

    // Unpinned branch read with startOffset must be refused InvalidInput.
    let unpinned = fixture.try_call(
        "file.read",
        vec![
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/big.txt")),
            ("startLine", SdkValue::Int(next_line.unwrap())),
            ("startOffset", SdkValue::Int(next_offset.unwrap())),
            (
                "offsetProof",
                SdkValue::text(next_proof.as_deref().unwrap()),
            ),
        ],
    );
    assert_eq!(unpinned.unwrap_err().code, "InvalidInput");

    // Non-newline offset must be refused InvalidInput.
    let mid_line = fixture.try_call(
        "file.read",
        vec![
            ("branch", SdkValue::text("main")),
            ("commit", SdkValue::text(&pin)),
            ("path", SdkValue::text("/big.txt")),
            ("startLine", SdkValue::Int(next_line.unwrap())),
            ("startOffset", SdkValue::Int(next_offset.unwrap() - 1)),
            (
                "offsetProof",
                SdkValue::text(next_proof.as_deref().unwrap()),
            ),
        ],
    );
    assert_eq!(mid_line.unwrap_err().code, "InvalidInput");

    let mut last_work = first_work;
    while let (Some(line), Some(off)) = (next_line, next_offset) {
        let before = fixture.work();
        let page = fixture.call(
            "file.read",
            vec![
                ("branch", SdkValue::text("main")),
                ("commit", SdkValue::text(&pin)),
                ("path", SdkValue::text("/big.txt")),
                ("startLine", SdkValue::Int(line)),
                ("endLine", SdkValue::Int(9_007_199_254_740_991)),
                ("startOffset", SdkValue::Int(off)),
                (
                    "offsetProof",
                    SdkValue::text(next_proof.as_deref().unwrap()),
                ),
            ],
        );
        last_work = fixture.since(before);
        assembled.push_str(page.get_text("text").unwrap());
        next_line = page.get_int("nextLine");
        next_offset = page.get_int("nextOffset");
        next_proof = page.get_text("nextOffsetProof").map(str::to_owned);
    }
    assert_eq!(assembled.lines().count(), 35_000);
    assert!(assembled.starts_with("read line 000001 "));
    assert!(assembled.ends_with("read line 035000 payload 0123456789abcdef0123456789\n"));
    assert!(
        last_work.object_ids <= first_work.object_ids * 2 + 4,
        "last file.read page with startOffset must read O(page) objects: first={first_work:?}, last={last_work:?}"
    );
    fixture.cleanup();
}

#[test]
fn read_positive_offset_needs_proof_of_the_text_prefix() {
    let fixture = Fixture::new("sdk-read-offset-binary-prefix", |source| {
        fs::write(source.join("binary.txt"), b"ab\0\nvalid-looking suffix\n").unwrap();
        fs::write(source.join("text.txt"), b"abc\nvalid-looking suffix\n").unwrap();
        2
    });
    let first = fixture.call(
        "file.read",
        vec![
            ("branch", SdkValue::text("main")),
            ("path", SdkValue::text("/text.txt")),
            ("endLine", SdkValue::Int(1)),
        ],
    );
    let pin = first.get("at").unwrap().get_text("id").unwrap();
    let request = vec![
        ("commit", SdkValue::text(pin)),
        ("path", SdkValue::text("/binary.txt")),
        ("startLine", SdkValue::Int(2)),
        ("binary", SdkValue::Bool(true)),
    ];
    assert!(fixture
        .call("file.read", request.clone())
        .get_bool("binary"));

    let mut seek = request;
    seek.push(("startOffset", SdkValue::Int(4)));
    assert_eq!(
        fixture
            .try_call("file.read", seek.clone())
            .unwrap_err()
            .code,
        "InvalidInput",
    );
    let proof = first.get_text("nextOffsetProof").unwrap();
    seek.push(("offsetProof", SdkValue::text(proof)));
    assert_eq!(
        fixture.try_call("file.read", seek).unwrap_err().code,
        "InvalidInput",
    );
    fixture.cleanup();
}

/// An in-file continuation's proof covers every filter, however long the
/// request is: a `paths` list larger than one control record still resumes.
#[test]
fn grep_offset_resume_with_paths_larger_than_a_control_record() {
    let fixture = Fixture::new("sdk-grep-resume-long-paths", |source| {
        fs::write(source.join("big.txt"), "needle one\nfiller\nneedle two\n").unwrap();
        1
    });
    // 9,000 copies of one path: about 99 KiB of filters, more than the
    // 64 KiB control record a wire encoding of the proof input allowed and
    // the 16 KiB payload the Store's query authenticator signs.
    let paths = SdkValue::List(vec![SdkValue::text("/big.txt"); 9_000]);
    let request = vec![
        ("branch", SdkValue::text("main")),
        ("pattern", SdkValue::text("needle")),
        ("paths", paths),
        ("pageSize", SdkValue::Int(1)),
    ];
    let first = fixture.call("file.grep", request.clone());
    let resume = first.get("nextResume").expect("a first page with more");
    assert_eq!(resume.get_int("offset"), Some(11));
    assert_eq!(resume.get_int("line"), Some(2));
    let mut next = request;
    next.extend([
        ("afterPath", resume.get("path").cloned().unwrap()),
        ("afterRoot", resume.get("root").cloned().unwrap_or_default()),
        ("afterOffset", SdkValue::Int(11)),
        ("afterLine", SdkValue::Int(2)),
        ("afterSkipped", SdkValue::Int(0)),
        ("afterProof", resume.get("proof").cloned().unwrap()),
    ]);
    let second = fixture.call("file.grep", next);
    let Some(SdkValue::List(items)) = second.get("items") else {
        panic!("missing items: {second:?}");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].get_int("line"), Some(3));
    assert!(second
        .get("nextResume")
        .is_none_or(|v| *v == SdkValue::Null));
    fixture.cleanup();
}

/// Pages `request` to its end through `nextResume` alone and returns every
/// item in order, with its cursors and final skipped count.
fn grep_pages(
    fixture: &Fixture,
    request: &[(&str, SdkValue)],
    size: i64,
) -> (Vec<SdkValue>, Vec<SdkValue>, i64) {
    let mut items = Vec::new();
    let mut cursors = Vec::new();
    let mut cursor: Option<SdkValue> = None;
    for _ in 0..10_000 {
        let mut args = request.to_vec();
        args.push(("pageSize", SdkValue::Int(size)));
        if let Some(resume) = &cursor {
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
                    args.push((arg, value.clone()));
                }
            }
        }
        let page = fixture.call("file.grep", args);
        let Some(SdkValue::List(found)) = page.get("items") else {
            panic!("missing items: {page:?}");
        };
        items.extend(found.iter().cloned());
        match page.get("nextResume") {
            Some(next @ SdkValue::Map(_)) => {
                cursors.push(next.clone());
                cursor = Some(next.clone());
            }
            _ => {
                assert!(!page.get_bool("hasMore"), "{page:?}");
                return (items, cursors, page.get_int("skipped").unwrap());
            }
        }
    }
    panic!("grep at page size {size} did not finish");
}

fn mixed_file() -> Vec<u8> {
    let mut bytes = b"needle needle\nplain\nneedle\n".to_vec();
    bytes.resize(16_384, b'\n');
    bytes.extend_from_slice(b"needle\n\0needle\n");
    bytes
}

#[test]
fn grep_count_keeps_matches_before_a_binary_window() {
    let fixture = Fixture::new("sdk-grep-count-binary", |source| {
        fs::write(source.join("mixed"), mixed_file()).unwrap();
        fs::write(source.join("binary"), b"\0needle\n").unwrap();
        2
    });
    for (pattern, extended) in [("needle", false), ("^needl[e]", true)] {
        let mut request = vec![
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text(pattern)),
            ("extended", SdkValue::Bool(extended)),
        ];
        let (lines, _, skipped) = grep_pages(&fixture, &request, 100);
        assert_eq!(lines.len(), 2);
        assert_eq!(skipped, 2);

        request.push(("count", SdkValue::Bool(true)));
        let (counts, _, skipped) = grep_pages(&fixture, &request, 100);
        assert_eq!(skipped, 2);
        assert_eq!(counts.len(), 1);
        assert_eq!(counts[0].get_text("path"), Some("/mixed"));
        assert_eq!(counts[0].get_int("count"), Some(lines.len() as i64));

        request.pop();
        request.push(("filesOnly", SdkValue::Bool(true)));
        let (files, _, skipped) = grep_pages(&fixture, &request, 100);
        assert_eq!(skipped, 1);
        assert_eq!(files, [SdkValue::map([("path", SdkValue::text("/mixed"))])]);
    }
    fixture.cleanup();
}

/// A legacy in-file skip and a numeric page can both switch to a signed
/// cursor. Looking ahead to the next root must not move the cursor past
/// an intervening binary file or count that file twice.
#[test]
fn grep_legacy_and_numeric_pages_resume_through_context() {
    let fixture = Fixture::new("sdk-grep-resume-context", |source| {
        fs::create_dir(source.join("d")).unwrap();
        fs::write(source.join("d/a"), b"hit\0a").unwrap();
        fs::write(source.join("d/b"), "hit\nhit\ntail\n").unwrap();
        fs::write(source.join("d/c"), b"hit\0c").unwrap();
        fs::write(source.join("z"), "hit\n").unwrap();
        5
    });
    let request = [
        ("branch", SdkValue::text("main")),
        ("pattern", SdkValue::text("hit")),
        ("after", SdkValue::Int(1)),
        (
            "paths",
            SdkValue::List(vec![SdkValue::text("/d"), SdkValue::text("/z")]),
        ),
    ];
    let (items, cursors, skipped) = grep_pages(&fixture, &request, 1);
    assert_eq!(items.len(), 4);
    assert_eq!(items[1].get_int("line"), Some(2));
    assert!(items[2].get_bool("context"));
    assert_eq!(items[3].get_text("path"), Some("/z"));
    assert_eq!(skipped, 2);
    let inside = &cursors[1];
    assert_eq!(inside.get_int("offset"), Some(8));
    assert_eq!(inside.get_int("line"), Some(3));
    assert_eq!(inside.get_int("following"), Some(1));
    let done = &cursors[2];
    assert!(done.get_bool("done"));
    for cursor in [inside, done] {
        assert_eq!(cursor.get_text("root"), Some("/d"));
        assert_eq!(cursor.get_text("path"), Some("/d/b"));
        assert_eq!(cursor.get_int("skipped"), Some(1));
    }

    let mut args = request.to_vec();
    args.push(("pageSize", SdkValue::Int(1)));
    args.push(("pagePos", SdkValue::Int(1)));
    let numeric = fixture.call("file.grep", args.clone());
    assert_eq!(numeric.get_int("nextPagePos"), Some(2));
    args.pop();
    args.extend([
        ("afterRoot", SdkValue::text("/d")),
        ("afterPath", SdkValue::text("/d/b")),
        ("afterSkip", SdkValue::Int(1)),
        ("afterSkipped", SdkValue::Int(1)),
    ]);
    let legacy = fixture.call("file.grep", args);
    let expected = SdkValue::List(vec![items[1].clone()]);
    for page in [numeric, legacy] {
        assert_eq!(page.get("items"), Some(&expected));
        assert_eq!(page.get("nextResume"), Some(inside));
    }
    fixture.cleanup();
}

#[test]
fn grep_count_pages_preserve_binary_skips_at_file_boundaries() {
    let fixture = Fixture::new("sdk-grep-count-pages", |source| {
        fs::write(source.join("a"), "needle\n").unwrap();
        fs::write(source.join("b"), mixed_file()).unwrap();
        fs::write(source.join("c"), "needle\n").unwrap();
        3
    });
    for paths in [vec!["/a", "/b", "/c"], vec!["/b", "/c"]] {
        let request = [
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text("needle")),
            ("count", SdkValue::Bool(true)),
            (
                "paths",
                SdkValue::List(paths.iter().copied().map(SdkValue::text).collect()),
            ),
        ];
        let (whole, _, skipped) = grep_pages(&fixture, &request, 100);
        assert_eq!(whole.len(), paths.len());
        assert_eq!(skipped, 1);
        let (paged, cursors, final_skipped) = grep_pages(&fixture, &request, 1);
        assert_eq!(paged, whole);
        assert_eq!(final_skipped, skipped);
        assert_eq!(cursors.len(), paths.len() - 1);
        for (cursor, path) in cursors.iter().zip(paths) {
            assert_eq!(cursor.get_text("path"), Some(path));
            assert_eq!(cursor.get_text("root"), Some(path));
            assert!(cursor.get_bool("done"));
            assert_eq!(cursor.get_int("skipped"), Some(i64::from(path == "/b")));
        }
    }
    fixture.cleanup();
}

/// Keyset pages give exactly the largest page's answer across nested roots, lines
/// that cross 16 KiB windows, context that ends a page on a before-context
/// line, and a NUL that appears only after a resume point.
#[test]
fn grep_keyset_pages_equal_one_unpaged_scan() {
    let fixture = Fixture::new("sdk-grep-keyset-equivalence", |source| {
        fs::create_dir_all(source.join("d/e")).unwrap();
        let mut long = String::new();
        for n in 1..=1_400 {
            // Lines of varied length so matches and line ends fall on both
            // sides of each 16 KiB window edge.
            let pad = "x".repeat((n * 37) % 90);
            if n % 9 == 0 || n % 9 == 2 {
                writeln!(long, "needle {n:05} {pad}").unwrap();
            } else {
                writeln!(long, "plain {n:05} {pad}").unwrap();
            }
        }
        assert!(long.len() > 4 * 16_384);
        fs::write(source.join("d/long.txt"), &long).unwrap();
        let mut late = String::new();
        for n in 1..=900 {
            writeln!(late, "needle late {n:04} 0123456789abcdef0123456789").unwrap();
        }
        let mut late = late.into_bytes();
        late.extend_from_slice(b"after\0binary needle\n");
        fs::write(source.join("d/e/late.txt"), &late).unwrap();
        fs::write(source.join("d/e/short.txt"), "needle short\n").unwrap();
        // Three files and the folders /d and /d/e.
        5
    });
    for context in [(0, 0), (2, 3)] {
        let request = vec![
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text("needle")),
            (
                "paths",
                SdkValue::List(vec![SdkValue::text("/d"), SdkValue::text("/d/e")]),
            ),
            ("before", SdkValue::Int(context.0)),
            ("after", SdkValue::Int(context.1)),
        ];
        let (whole, _, _) = grep_pages(&fixture, &request, 1_000);
        assert!(whole.len() > 100, "{context:?}: {}", whole.len());
        // The NUL's window is binary: nothing from it is reported.
        assert!(
            whole
                .iter()
                .all(|item| !item.get_text("text").unwrap_or("").contains("binary")),
            "{context:?}: a line of the binary window was reported"
        );
        for size in [1, 2, 3, 7] {
            let (paged, cursors, _) = grep_pages(&fixture, &request, size);
            assert_eq!(paged.len(), whole.len(), "{context:?} size {size}");
            assert!(paged == whole, "{context:?} size {size}: pages differ");
            if size == 1 {
                // The resume points really fall where the test claims: past
                // the first 16 KiB window, in a file under the nested root /d/e, and
                // (with context) inside a pending after-context.
                assert!(cursors
                    .iter()
                    .any(|c| c.get_int("offset").is_some_and(|o| o > 16_384)));
                assert!(cursors
                    .iter()
                    .any(|c| c.get_text("path").is_some_and(|p| p.starts_with("/d/e/"))));
                if context.1 > 0 {
                    assert!(cursors
                        .iter()
                        .any(|c| c.get_int("following").is_some_and(|f| f > 0)));
                }
            }
        }
    }
    fixture.cleanup();
}

/// Keyset fields that would be ignored or contradict each other are refused,
/// never treated as a first page.
#[test]
fn grep_refuses_orphan_and_mixed_keyset_fields() {
    let fixture = Fixture::new("sdk-grep-keyset-refusals", |source| {
        fs::write(source.join("text.txt"), "needle one\nneedle two\n").unwrap();
        1
    });
    let base = vec![
        ("branch", SdkValue::text("main")),
        ("pattern", SdkValue::text("needle")),
        ("pageSize", SdkValue::Int(1)),
    ];
    let first = fixture.call("file.grep", base.clone());
    let resume = first.get("nextResume").unwrap().clone();
    let refused = |extra: Vec<(&str, SdkValue)>| {
        let mut args = base.clone();
        args.extend(extra);
        fixture.try_call("file.grep", args).unwrap_err().code
    };
    // The first page ends inside text.txt, so its cursor is an offset.
    assert_eq!(resume.get_int("line"), Some(2), "{resume:?}");
    let offset = resume.get("offset").cloned().unwrap();
    let line = resume.get("line").cloned().unwrap();
    let proof = resume.get("proof").cloned().unwrap();
    let path = resume.get("path").cloned().unwrap();
    // Orphans: no afterPath.
    for orphan in [
        vec![("afterOffset", offset.clone()), ("afterLine", line.clone())],
        vec![("afterProof", proof.clone())],
        vec![("afterDone", SdkValue::Bool(true))],
        vec![("afterFollowing", SdkValue::Int(1))],
        vec![("afterRoot", SdkValue::text("/"))],
        vec![("afterSkip", SdkValue::Int(1))],
        vec![("afterSkipped", SdkValue::Int(1))],
    ] {
        assert_eq!(refused(orphan), "InvalidInput");
    }
    // Mixed: a legacy skip with an offset or done, or a proof alone.
    assert_eq!(
        refused(vec![
            ("afterPath", path.clone()),
            ("afterOffset", offset),
            ("afterLine", line),
            ("afterProof", proof.clone()),
            ("afterSkip", SdkValue::Int(1)),
        ]),
        "InvalidInput"
    );
    assert_eq!(
        refused(vec![
            ("afterPath", path.clone()),
            ("afterDone", SdkValue::Bool(true)),
            ("afterSkip", SdkValue::Int(1)),
        ]),
        "InvalidInput"
    );
    assert_eq!(
        refused(vec![("afterPath", path), ("afterProof", proof)]),
        "InvalidInput"
    );
    fixture.cleanup();
}

#[test]
fn grep_admits_delivered_prefixes_of_large_text_and_binary_files() {
    let fixture = Fixture::new("sdk-grep-large-prefix", |source| {
        let mut data = vec![b'x'; 17 * 1024 * 1024];
        data[0] = 0;
        fs::write(source.join("a"), &data).unwrap();
        data[..14].copy_from_slice(b"needle\nneedle\n");
        fs::write(source.join("b"), &data).unwrap();
        2
    });
    let base = vec![
        ("branch", SdkValue::text("main")),
        ("path", SdkValue::text("/")),
        ("pattern", SdkValue::text("needle")),
        ("pageSize", SdkValue::Int(1)),
    ];
    let first = fixture.call("file.grep", base.clone());
    let Some(SdkValue::List(first_items)) = first.get("items") else {
        panic!("missing items: {first:?}");
    };
    assert_eq!(first_items.len(), 1);
    assert_eq!(first_items[0].get_text("path"), Some("/b"));
    assert_eq!(first_items[0].get_int("line"), Some(1));
    assert!(first.get_bool("hasMore"));
    assert_eq!(first.get_int("skipped"), Some(1));

    let resume = first.get("nextResume").expect("nextResume after first hit");
    let mut second_args = base;
    for (field, arg) in [
        ("path", "afterPath"),
        ("root", "afterRoot"),
        ("offset", "afterOffset"),
        ("line", "afterLine"),
        ("proof", "afterProof"),
        ("skipped", "afterSkipped"),
    ] {
        if let Some(value) = resume.get(field) {
            second_args.push((arg, value.clone()));
        }
    }
    let second = fixture.call("file.grep", second_args);
    let Some(SdkValue::List(second_items)) = second.get("items") else {
        panic!("missing items: {second:?}");
    };
    assert_eq!(second_items.len(), 1);
    assert_eq!(second_items[0].get_text("path"), Some("/b"));
    assert_eq!(second_items[0].get_int("line"), Some(2));
    assert!(!second.get_bool("hasMore"));
    assert_eq!(second.get_int("skipped"), Some(1));
    fixture.cleanup();
}
