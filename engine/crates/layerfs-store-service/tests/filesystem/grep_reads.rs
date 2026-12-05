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
