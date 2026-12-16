//! #1265: `branch.merge` merges a text file larger than the 1 MiB that diffs
//! and patches compare line by line, up to `MAXIMUM_MERGE_TEXT_BYTES` and
//! `MAXIMUM_MERGE_TEXT_LINES` a side past 1 MiB. Past either the conflict is
//! `too_large`; a file that is not text stays `binary`. The cases are the
//! issue's: 64-byte lines, one side changing the first line and the other
//! the last.
use crate::support;

use layerfs_content::compare::text::{
    MAXIMUM_MERGE_TEXT_BYTES, MAXIMUM_MERGE_TEXT_LINES, MAXIMUM_TEXT_BYTES,
};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use support::{write, Fixture};

const PATH: &str = "/big.txt";

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// `count` lines of 64 bytes each: `line 000001 000…001`.
fn lines(count: usize) -> String {
    (1..=count)
        .map(|n| format!("line {n:06} {n:051}\n"))
        .collect::<Vec<_>>()
        .concat()
}

/// `text` with line `n` (1-based) upper-cased at its first word.
fn shout(text: &str, n: usize) -> String {
    let from = format!("line {n:06} ");
    let to = format!("LINE {n:06} ");
    let at = text.find(&from).expect("the line is there");
    let mut out = text.to_owned();
    out.replace_range(at..at + from.len(), &to);
    out
}

fn fixture(label: &str, base: &[u8]) -> Fixture {
    let base = base.to_vec();
    Fixture::new(label, move |source| {
        fs::write(source.join(&PATH[1..]), base).unwrap();
        1
    })
}

/// Forks `<name>-l` and `<name>-r` from `from`, writes `ours` and `theirs`
/// to the file on them, and merges them into `name`.
fn merge(
    fixture: &Fixture,
    from: &str,
    name: &str,
    ours: impl Into<Vec<u8>>,
    theirs: impl Into<Vec<u8>>,
) -> Result<SdkValue, SdkRefusal> {
    let (l, r) = (format!("{name}-l"), format!("{name}-r"));
    for side in [&l, &r] {
        fixture.call(
            "branch.fork",
            vec![("name", text(side)), ("from", text(from))],
        );
    }
    fixture.apply(&l, vec![write(PATH, ours)]);
    fixture.apply(&r, vec![write(PATH, theirs)]);
    fixture.try_call(
        "branch.merge",
        vec![
            ("branch", text(&l)),
            ("with", text(&r)),
            ("name", text(name)),
        ],
    )
}

/// The kinds a refused merge's conflicts name.
fn kinds(refusal: &SdkRefusal) -> Vec<String> {
    assert_eq!(refusal.code, "Conflict", "{refusal:?}");
    match refusal.detail.get("conflicts") {
        Some(SdkValue::List(conflicts)) => conflicts
            .iter()
            .map(|conflict| conflict.get_text("kind").unwrap_or("").to_owned())
            .collect(),
        other => panic!("Conflict detail without conflicts: {other:?}"),
    }
}

/// Line `n` (1-based) of the file on `branch`, without its newline.
fn line(fixture: &Fixture, branch: &str, n: usize) -> String {
    let reply = fixture.call(
        "file.read",
        vec![
            ("branch", text(branch)),
            ("path", text(PATH)),
            ("startLine", SdkValue::Int(n as i64)),
            ("endLine", SdkValue::Int(n as i64)),
        ],
    );
    reply
        .get_text("text")
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}

#[test]
fn a_text_past_one_mebibyte_merges_line_by_line() {
    let base = lines(17_000);
    assert!(base.len() as u64 > MAXIMUM_TEXT_BYTES);
    let fixture = fixture("t1265-over", base.as_bytes());
    let merged = merge(
        &fixture,
        "main",
        "over",
        shout(&base, 1),
        shout(&base, 17_000),
    );
    assert!(merged.is_ok(), "{merged:?}");
    assert!(line(&fixture, "over", 1).starts_with("LINE 000001 "));
    assert!(line(&fixture, "over", 17_000).starts_with("LINE 017000 "));
    assert!(line(&fixture, "over", 2).starts_with("line 000002 "));
    fixture.cleanup();
}

#[test]
fn one_line_both_sides_changed_in_a_large_text_is_a_content_conflict() {
    let base = lines(17_000);
    let fixture = fixture("t1265-content", base.as_bytes());
    let ours = base.replacen("line 008000 ", "OURS 008000 ", 1);
    let theirs = base.replacen("line 008000 ", "THEIRS 008000 ", 1);
    let refusal = merge(&fixture, "main", "content", ours, theirs).expect_err("one line, two ways");
    assert_eq!(kinds(&refusal), ["content"]);
    let conflicts = match refusal.detail.get("conflicts") {
        Some(SdkValue::List(conflicts)) => conflicts,
        other => panic!("{other:?}"),
    };
    assert_eq!(conflicts[0].get_int("blocks"), Some(1), "{conflicts:?}");
    let hunk = match conflicts[0].get("hunks") {
        Some(SdkValue::List(hunks)) => hunks[0].clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(hunk.get_int("line"), Some(8000), "{hunk:?}");
    fixture.cleanup();
}

/// A merge's result may be larger than its inputs: two sides under 1 MiB
/// merge into a file over it, and the next merge of that file still merges.
#[test]
fn a_text_a_merge_grew_past_one_mebibyte_merges_again() {
    let base = lines(16_380);
    let fixture = fixture("t1265-grow", base.as_bytes());
    let top = (1..=3)
        .map(|n| format!("topp {n:06} {n:051}\n"))
        .collect::<Vec<_>>()
        .concat();
    let tail = (1..=3)
        .map(|n| format!("tail {n:06} {n:051}\n"))
        .collect::<Vec<_>>()
        .concat();
    let (ours, theirs) = (format!("{top}{base}"), format!("{base}{tail}"));
    assert!(ours.len() as u64 <= MAXIMUM_TEXT_BYTES);
    merge(&fixture, "main", "grow", ours, theirs).expect("both additions merge");
    let grown = format!("{top}{base}{tail}");
    assert!(grown.len() as u64 > MAXIMUM_TEXT_BYTES);
    assert_eq!(
        line(&fixture, "grow", 16_386),
        "tail 000003 ".to_owned() + &format!("{:051}", 3)
    );
    let next = merge(
        &fixture,
        "grow",
        "next",
        grown.replacen("line 000001 ", "LINE 000001 ", 1),
        grown.replacen("line 016380 ", "LINE 016380 ", 1),
    );
    assert!(next.is_ok(), "{next:?}");
    assert!(line(&fixture, "next", 4).starts_with("LINE 000001 "));
    assert!(line(&fixture, "next", 16_383).starts_with("LINE 016380 "));
    fixture.cleanup();
}

#[test]
fn a_file_with_a_nul_byte_stays_binary() {
    let fixture = fixture("t1265-nul", b"x\0\n");
    let refusal =
        merge(&fixture, "main", "nul", &b"a\0\n"[..], &b"b\0\n"[..]).expect_err("not text");
    assert_eq!(kinds(&refusal), ["binary"]);
    fixture.cleanup();
}

/// Exactly the byte bound merges line by line.
#[test]
fn a_text_of_exactly_the_merge_byte_bound_merges() {
    let base = lines(MAXIMUM_MERGE_TEXT_BYTES as usize / 64);
    assert_eq!(base.len() as u64, MAXIMUM_MERGE_TEXT_BYTES);
    let fixture = fixture("t1265-exact", base.as_bytes());
    let count = base.len() / 64;
    merge(
        &fixture,
        "main",
        "exact",
        shout(&base, 1),
        shout(&base, count),
    )
    .expect("merges");
    assert!(line(&fixture, "exact", 1).starts_with("LINE 000001 "));
    assert!(line(&fixture, "exact", count).starts_with(&format!("LINE {count:06} ")));
    fixture.cleanup();
}

/// A side too large to read whole is judged by its first 8,000 bytes, as
/// git does: a large file with a NUL byte there stays `binary`.
#[test]
fn a_binary_past_the_merge_byte_bound_stays_binary() {
    let mut base = lines(MAXIMUM_MERGE_TEXT_BYTES as usize / 64 + 1).into_bytes();
    base[10] = 0;
    let fixture = fixture("t1265-big-binary", &base);
    let mut ours = base.clone();
    ours[100] = b'O';
    let mut theirs = base.clone();
    let end = theirs.len() - 2;
    theirs[end] = b'T';
    let refusal = merge(&fixture, "main", "big-binary", ours, theirs).expect_err("both changed");
    assert_eq!(kinds(&refusal), ["binary"]);
    fixture.cleanup();
}

/// Only the head decides `binary`: a NUL byte after it, or a character
/// the head's cut splits, leaves a large file `too_large`.
#[test]
fn past_the_merge_byte_bound_only_the_head_decides_binary() {
    let text = lines(MAXIMUM_MERGE_TEXT_BYTES as usize / 64 + 1);
    let mut late_nul = text.clone();
    late_nul.replace_range(9000..9001, "\0");
    let mut split = text.clone();
    split.replace_range(7999..8000, "\u{e9}");
    assert_eq!(
        split.as_bytes()[7999],
        0xC3,
        "the head ends inside a character"
    );
    let count = text.len() / 64;
    for (label, base) in [("late-nul", late_nul), ("split", split)] {
        let fixture = fixture(&format!("t1265-{label}"), base.as_bytes());
        let refusal = merge(
            &fixture,
            "main",
            label,
            shout(&base, 1),
            shout(&base, count),
        )
        .expect_err("past the byte bound");
        assert_eq!(kinds(&refusal), ["too_large"], "{label}");
        fixture.cleanup();
    }
}

#[test]
fn a_text_past_the_merge_byte_bound_is_too_large() {
    let base = lines(MAXIMUM_MERGE_TEXT_BYTES as usize / 64 + 1);
    assert!(base.len() as u64 > MAXIMUM_MERGE_TEXT_BYTES);
    let fixture = fixture("t1265-bytes", base.as_bytes());
    let count = base.len() / 64;
    let refusal = merge(
        &fixture,
        "main",
        "bytes",
        shout(&base, 1),
        shout(&base, count),
    )
    .expect_err("past the byte bound");
    assert_eq!(kinds(&refusal), ["too_large"]);
    fixture.cleanup();
}

/// Short lines make a merge's per-line memory the larger part. Within
/// 1 MiB any line count merges, as before; past it a side of exactly the
/// bound's lines (one newline fewer) merges and one line more is `too_large`.
#[test]
fn a_text_past_one_mebibyte_and_the_line_bound_is_too_large() {
    let empty = MAXIMUM_TEXT_BYTES as usize - 1;
    for (label, line, count, merges) in [
        ("t1265-lines-1mib", "\n", empty, true),
        (
            "t1265-lines-under",
            "abcd\n",
            MAXIMUM_MERGE_TEXT_LINES - 1,
            true,
        ),
        ("t1265-lines-over", "abc\n", MAXIMUM_MERGE_TEXT_LINES, false),
    ] {
        let base = line.repeat(count);
        assert_eq!(
            base.len() as u64 > MAXIMUM_TEXT_BYTES,
            label != "t1265-lines-1mib"
        );
        let fixture = fixture(label, base.as_bytes());
        let merged = merge(
            &fixture,
            "main",
            "lines",
            format!("a{base}"),
            format!("{base}b"),
        );
        match merges {
            true => assert!(merged.is_ok(), "{label}: {merged:?}"),
            false => assert_eq!(
                kinds(&merged.expect_err("past the line bound")),
                ["too_large"]
            ),
        }
        fixture.cleanup();
    }
}
