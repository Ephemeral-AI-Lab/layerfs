//! layerfs-project#275: `file.edit` on files of several read windows
//! (128 KiB each), which it reads window by window: a match or a character
//! across a window's edge is found and checked whole, a NUL or invalid UTF-8
//! anywhere is `Binary`, every match is counted, the tail shifts right and left
//! exactly, and two edits of one file in one call see each other. Each result
//! is checked by writing the expected bytes, which must change nothing
//! (`UpToDate`).
use crate::support;

use layerfs_protocol::sdk::SdkValue;
use std::fs;
use support::Fixture;

/// Past five read windows of numbered lines with two- and three-byte
/// characters. The first line's length is chosen so that a window's edge
/// falls inside a character and inside a match of each text the tests
/// replace, before and after the shifts ([`cut`] checks it).
fn text() -> String {
    const FIRST: usize = 12;
    let bytes = FIRST + 5 * layerfs_overlay::READ_WINDOW + 1000;
    let (mut text, mut n) = ("x".repeat(FIRST), 0u64);
    while text.len() < bytes {
        text.push_str(&format!("ligne {n} — café 漢字 token{}\n", n % 7));
        n += 1;
    }
    text
}

/// Whether a read window's edge falls inside one of `text`'s matches of
/// `pattern`.
fn cut(text: &str, pattern: &str) -> bool {
    text.match_indices(pattern).any(|(at, _)| {
        let edge = at.next_multiple_of(layerfs_overlay::READ_WINDOW);
        at < edge && edge < at + pattern.len()
    })
}

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn edit(fixture: &Fixture, path: &str, old: &str, new: &str, all: bool) -> Result<i64, String> {
    let mut fields = vec![
        ("branch", t("feat")),
        ("path", t(path)),
        ("oldText", t(old)),
        ("newText", t(new)),
    ];
    if all {
        fields.push(("replaceAll", SdkValue::Bool(true)));
    }
    fixture
        .try_call("file.edit", fields)
        .map(|reply| reply.get_int("replaced").expect("replaced"))
        .map_err(|refusal| refusal.code)
}

/// The file at `path` on Branch `feat` holds exactly `expected`.
fn holds(fixture: &Fixture, path: &str, expected: &str) {
    let reply = fixture.call(
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t(path)),
            ("content", t(expected)),
        ],
    );
    assert_eq!(reply.get_text("kind"), Some("UpToDate"), "{path}");
}

#[test]
fn large_edits_replace_exactly_across_windows() {
    let original = text();
    let fixture = Fixture::new("edit-large-text", |source| {
        fs::write(source.join("a.txt"), &original).unwrap();
        fs::write(source.join("b.txt"), &original).unwrap();
        2
    });
    fixture.fork("feat");
    let mut a = original.clone();

    // Every occurrence, longer: matches all through the file, the tail
    // shifted after each, from the back.
    assert!(cut(&a, "token3"));
    let count = a.matches("token3").count() as i64;
    assert_eq!(
        edit(&fixture, "/a.txt", "token3", "TOKEN-three", true),
        Ok(count)
    );
    a = a.replace("token3", "TOKEN-three");
    holds(&fixture, "/a.txt", &a);

    // Every occurrence, shorter, with a multi-byte pattern.
    assert!(cut(&a, "café 漢字"));
    let count = a.matches("café 漢字").count() as i64;
    assert_eq!(edit(&fixture, "/a.txt", "café 漢字", "字", true), Ok(count));
    a = a.replace("café 漢字", "字");
    holds(&fixture, "/a.txt", &a);

    // One occurrence near the end, longer; and one near the start, shorter.
    let last = format!("ligne {} ", a.lines().count() - 2);
    assert_eq!(a.matches(&last).count(), 1);
    assert_eq!(
        edit(&fixture, "/a.txt", &last, "LAST LINE BUT ONE ", false),
        Ok(1)
    );
    a = a.replacen(&last, "LAST LINE BUT ONE ", 1);
    assert_eq!(edit(&fixture, "/a.txt", "ligne 2 —", "2", false), Ok(1));
    a = a.replacen("ligne 2 —", "2", 1);
    holds(&fixture, "/a.txt", &a);

    // Same length: no shift.
    assert_eq!(
        edit(&fixture, "/a.txt", "ligne 77 —", "LIGNE 77 —", false),
        Ok(1)
    );
    a = a.replacen("ligne 77 —", "LIGNE 77 —", 1);
    holds(&fixture, "/a.txt", &a);

    // Refusals on a large file: no match, and every match counted.
    assert!(cut(&a, "token5"));
    assert_eq!(
        edit(&fixture, "/a.txt", "absent text", "x", false),
        Err("NoMatch".to_owned())
    );
    let refusal = fixture
        .try_call(
            "file.edit",
            vec![
                ("branch", t("feat")),
                ("path", t("/a.txt")),
                ("oldText", t("token5")),
                ("newText", t("x")),
            ],
        )
        .expect_err("ambiguous");
    assert_eq!(refusal.code, "AmbiguousMatch");
    assert_eq!(
        refusal.detail.get_int("matches"),
        Some(a.matches("token5").count() as i64)
    );

    let first: Vec<_> = a
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("token5"))
        .take(8)
        .map(|(i, _)| (i + 1).to_string())
        .collect();
    assert_eq!(
        refusal.message,
        format!(
            "the old text occurs {} times in /a.txt\nat lines {}, ...; replace all of them or give more context",
            a.matches("token5").count(),
            first.join(", ")
        )
    );

    // Two edits of one file in one call: the second reads what the first
    // wrote.
    let reply = fixture.call(
        "file.edit",
        vec![
            ("branch", t("feat")),
            (
                "edits",
                SdkValue::List(vec![
                    SdkValue::map([
                        ("op", t("edit")),
                        ("path", t("/b.txt")),
                        ("oldText", t("token1")),
                        ("newText", t("token-one-longer")),
                        ("replaceAll", SdkValue::Bool(true)),
                    ]),
                    SdkValue::map([
                        ("op", t("edit")),
                        ("path", t("/b.txt")),
                        ("oldText", t("token-one-longer\nligne 9 ")),
                        ("newText", t("1\n9 ")),
                    ]),
                ]),
            ),
        ],
    );
    assert_eq!(reply.get_text("kind"), Some("Committed"));
    let b = original.replace("token1", "token-one-longer").replacen(
        "token-one-longer\nligne 9 ",
        "1\n9 ",
        1,
    );
    holds(&fixture, "/b.txt", &b);
    fixture.cleanup();
}

#[test]
fn multiline_matches_start_before_the_window_boundary() {
    // The first character of the first match straddles the read boundary.
    let needle = "漢\r\n🦀\n";
    let body = format!(
        "\n{}{needle}\n{needle}{}",
        "x".repeat(layerfs_overlay::READ_WINDOW - 2),
        "z".repeat(1 << 20)
    );
    let fixture = Fixture::new("edit-start-lines", |source| {
        fs::write(source.join("a.txt"), &body).unwrap();
        1
    });
    fixture.fork("feat");
    let refusal = fixture
        .try_call(
            "file.edit",
            vec![
                ("branch", t("feat")),
                ("path", t("/a.txt")),
                ("oldText", t(needle)),
                ("newText", t("x")),
                ("showChanges", SdkValue::Bool(true)),
            ],
        )
        .expect_err("two matches");
    assert_eq!(refusal.code, "AmbiguousMatch");
    assert_eq!(refusal.detail.get_int("matches"), Some(2));
    assert_eq!(
        refusal.message,
        "the old text occurs 2 times in /a.txt\nat lines 2, 5; replace all of them or give more context"
    );
    holds(&fixture, "/a.txt", &body);
    fixture.cleanup();
}

#[test]
fn a_dense_first_window_does_not_hide_a_later_match_or_a_binary_tail() {
    let n = layerfs_overlay::READ_WINDOW;
    let text = format!("{}{}x", "x".repeat(n), "\n".repeat(n));
    let fixture = Fixture::new("edit-dense", |dir| {
        fs::write(dir.join("a.txt"), &text).unwrap();
        fs::write(dir.join("b.txt"), format!("{text}\0")).unwrap();
        2
    });
    fixture.fork("feat");
    let refusal = fixture
        .try_call(
            "file.edit",
            vec![
                ("branch", t("feat")),
                ("path", t("/a.txt")),
                ("oldText", t("x")),
                ("newText", t("y")),
            ],
        )
        .expect_err("ambiguous across windows");
    assert_eq!(refusal.code, "AmbiguousMatch");
    assert_eq!(refusal.detail.get_int("matches"), Some(n as i64 + 1));
    assert!(refusal.message.contains(&format!("at lines 1, {};", n + 1)));
    assert_eq!(
        edit(&fixture, "/b.txt", "x", "y", false),
        Err("Binary".to_owned())
    );
    holds(&fixture, "/a.txt", &text);
    fixture.cleanup();
}

#[test]
fn large_files_that_are_not_text_are_binary() {
    let body = text();
    assert!(cut(&body, "漢") || cut(&body, "字") || cut(&body, "é"));
    let at = |fraction: usize| {
        let mut i = body.len() * fraction / 4;
        while !body.is_char_boundary(i) {
            i += 1;
        }
        i
    };
    let mut nul = body.clone().into_bytes();
    nul.insert(at(3), 0);
    let mut invalid = body.clone().into_bytes();
    invalid.insert(at(2), 0xff);
    // A character the file's end leaves incomplete.
    let mut cut = body.clone().into_bytes();
    cut.extend_from_slice(&"漢".as_bytes()[..2]);
    // Its first two bytes then its last one: whole, and valid.
    let mut whole = body.clone().into_bytes();
    whole.extend_from_slice("漢".as_bytes());
    let fixture = Fixture::new("edit-large-binary", |source| {
        fs::write(source.join("nul.txt"), &nul).unwrap();
        fs::write(source.join("invalid.txt"), &invalid).unwrap();
        fs::write(source.join("cut.txt"), &cut).unwrap();
        fs::write(source.join("whole.txt"), &whole).unwrap();
        4
    });
    fixture.fork("feat");
    for path in ["/nul.txt", "/invalid.txt", "/cut.txt"] {
        // Refused whether or not the old text occurs.
        assert_eq!(
            edit(&fixture, path, "ligne 5 ", "x", false),
            Err("Binary".to_owned()),
            "{path}"
        );
        assert_eq!(
            edit(&fixture, path, "absent text", "x", false),
            Err("Binary".to_owned()),
            "{path}"
        );
    }
    assert_eq!(
        edit(&fixture, "/whole.txt", "token2\n", "2\n", true).map(|_| ()),
        Ok(())
    );
    let expected = format!("{}漢", body.replace("token2\n", "2\n"));
    holds(&fixture, "/whole.txt", &expected);
    fixture.cleanup();
}

#[test]
fn new_text_longer_than_one_write_window() {
    // Past one write window (256 KiB), so the new text is written in pieces.
    let n = layerfs_overlay::WRITE_WINDOW + 44 * 1024;
    let (a, b, c) = ("a".repeat(n), "b".repeat(n), "c".repeat(n - 7));
    let fixture = Fixture::new("edit-long-new-text", |source| {
        fs::write(source.join("a.txt"), "head\ntoken\ntail\n").unwrap();
        fs::write(source.join("b.txt"), "head\ntoken\ntail\n").unwrap();
        2
    });
    fixture.fork("feat");
    // Longer, the same length and shorter.
    assert_eq!(edit(&fixture, "/a.txt", "token", &a, false), Ok(1));
    holds(&fixture, "/a.txt", &format!("head\n{a}\ntail\n"));
    assert_eq!(edit(&fixture, "/a.txt", &a, &b, false), Ok(1));
    holds(&fixture, "/a.txt", &format!("head\n{b}\ntail\n"));
    assert_eq!(edit(&fixture, "/a.txt", &b, &c, false), Ok(1));
    holds(&fixture, "/a.txt", &format!("head\n{c}\ntail\n"));
    // Through file.apply.
    let changes = SdkValue::List(vec![SdkValue::map([
        ("op", t("edit")),
        ("path", t("/b.txt")),
        ("oldText", t("token")),
        ("newText", t(&a)),
    ])]);
    let reply = fixture.call(
        "file.apply",
        vec![("branch", t("feat")), ("changes", changes)],
    );
    assert_eq!(reply.get_text("kind"), Some("Committed"));
    holds(&fixture, "/b.txt", &format!("head\n{a}\ntail\n"));
    fixture.cleanup();
}

#[test]
fn new_text_at_the_edges_of_a_write_window() {
    // One window exactly, one byte past it, and two windows, the last with
    // a character across the first window's edge.
    let w = layerfs_overlay::WRITE_WINDOW;
    let lengths = [w, w + 1, 2 * w];
    let fixture = Fixture::new("edit-window-edges", |source| {
        for n in 0..lengths.len() {
            fs::write(source.join(format!("{n}.txt")), "head\ntoken\ntail\n").unwrap();
        }
        lengths.len()
    });
    fixture.fork("feat");
    for (n, length) in lengths.into_iter().enumerate() {
        let new = "漢".repeat(length / 3) + &"z".repeat(length % 3);
        assert_eq!(new.len(), length);
        let path = format!("/{n}.txt");
        assert_eq!(edit(&fixture, &path, "token", &new, false), Ok(1));
        holds(&fixture, &path, &format!("head\n{new}\ntail\n"));
    }
    assert!(!"漢".repeat(2 * w / 3).is_char_boundary(w));
    fixture.cleanup();
}

#[test]
fn replace_all_uses_leftmost_matches_in_both_directions() {
    // Match "aa" from the left even when shifting the suffix from the
    // right. A gap also crosses the first read boundary inside a character.
    let original = format!(
        "{}{}漢{}🦀end",
        "a".repeat(8193),
        ".".repeat(layerfs_overlay::READ_WINDOW - 8194),
        "aaa.".repeat(4200)
    );
    let fixture = Fixture::new("edit-many", |source| {
        for name in ["grow", "same", "shrink", "remove"] {
            fs::write(source.join(name), &original).unwrap();
        }
        fs::write(source.join("bad"), format!("{original}\0")).unwrap();
        5
    });
    fixture.fork("feat");
    let count = original.matches("aa").count() as i64;
    for (path, replacement) in [
        ("/grow", "漢字"),
        ("/same", "AB"),
        ("/shrink", "b"),
        ("/remove", ""),
    ] {
        assert_eq!(edit(&fixture, path, "aa", replacement, true), Ok(count));
        holds(&fixture, path, &original.replace("aa", replacement));
    }
    for replacement in ["aa", "longer"] {
        assert_eq!(
            edit(&fixture, "/bad", "aa", replacement, true),
            Err("Binary".to_owned())
        );
    }
    fixture.cleanup();
}

#[test]
fn dense_edits_validate_before_using_overlay_space() {
    // Enough room for a normal edit. Storing one u64 per match before
    // checking the suffix would already exceed the overlay quota.
    let body = "x".repeat(layerfs_overlay::READ_WINDOW);
    let bad = format!("{body}\0");
    let fixture = Fixture::with_quota("edit-quota", 200, |source| {
        fs::write(source.join("bad"), &bad).unwrap();
        fs::write(source.join("ok"), format!("{body}!")).unwrap();
        2
    });
    fixture.fork("feat");
    let store = &fixture.service.store;
    let stack = layerfs_store_service::lookup::project(store, "installed").unwrap();
    let branch = layerfs_store_service::lookup::branch(store, &stack, "feat").unwrap();
    let head = || store.history().branch_snapshot(branch.id).unwrap().unwrap();
    let before = head();
    assert_eq!(
        edit(&fixture, "/bad", "x", "y", true),
        Err("Binary".to_owned())
    );
    assert_eq!(head(), before);
    holds(&fixture, "/bad", &bad);
    assert_eq!(edit(&fixture, "/ok", "x", "y", true), Ok(body.len() as i64));
    holds(&fixture, "/ok", &format!("{}!", "y".repeat(body.len())));
    fixture.cleanup();
}

#[test]
fn replacements_at_and_above_the_retained_offset_limit() {
    let sample = |n| {
        format!(
            "{}{}{}",
            "before".repeat(25_000),
            "aaa🙂".repeat(n),
            "after".repeat(60_000)
        )
    };
    let fixture = Fixture::new("edit-limit", |source| {
        for n in [4096, 4097] {
            fs::write(source.join(n.to_string()), sample(n)).unwrap();
        }
        2
    });
    fixture.fork("feat");
    for n in [4096, 4097] {
        let path = format!("/{n}");
        let input = sample(n);
        let replacement = "漢".repeat(24);
        assert_eq!(
            edit(&fixture, &path, "aa", &replacement, true),
            Ok(n as i64)
        );
        holds(&fixture, &path, &input.replace("aa", &replacement));
        assert_eq!(
            edit(&fixture, &path, &replacement, "aa", true),
            Ok(n as i64)
        );
        holds(&fixture, &path, &input);
    }
    fixture.cleanup();
}

#[test]
fn equal_length_edits_do_not_rewrite_wide_gaps() {
    // 4,097 matches trigger the second pass. Only the matched bytes
    // fit the quota, not eight full read windows of unchanged gaps.
    let window = layerfs_overlay::READ_WINDOW;
    let mut original = "x".repeat(4081);
    original.push_str(&".".repeat(window - original.len()));
    original.push_str(&format!("x{}x", ".".repeat(window - 2)).repeat(8));
    let fixture = Fixture::with_quota("edit-gaps", 200, |source| {
        fs::write(source.join("file"), &original).unwrap();
        1
    });
    fixture.fork("feat");
    assert_eq!(edit(&fixture, "/file", "x", "y", true), Ok(4097));
    holds(&fixture, "/file", &original.replace('x', "y"));
    fixture.cleanup();
}
