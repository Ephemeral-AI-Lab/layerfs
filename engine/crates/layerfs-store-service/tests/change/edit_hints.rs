//! Diagnostics stay within the pre-edit view. A hint never admits a change.
use crate::support::Fixture;
use layerfs_protocol::sdk::SdkValue;
use std::fs;

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

const MISSING: &str = "the old text is not in /a.txt";

fn miss(fixture: &Fixture, old: &str, preview: bool) -> String {
    let error = fixture
        .try_call(
            "file.edit",
            vec![
                ("branch", t("feat")),
                ("path", t("/a.txt")),
                ("oldText", t(old)),
                ("newText", t("never written")),
                ("showChanges", SdkValue::Bool(preview)),
            ],
        )
        .expect_err("only an exact match can edit");
    assert_eq!(error.code, "NoMatch");
    assert_eq!(error.detail.get_int("matches"), Some(0));
    error.message
}

#[test]
fn a_unique_close_span_can_cross_lines_and_shift_either_side_of_a_seed() {
    let text = "begin\r\nfn run() {\r\n    let timeout = 5000;\r\n}\r\n終わり🦀abc\n";
    let fixture = Fixture::new("edit-close", |dir| {
        fs::write(dir.join("a.txt"), text).unwrap();
        1
    });
    fixture.fork("feat");
    let hint =
        format!("{MISSING}\nclosest match\n2| fn run() {{\n3|     let timeout = 5000;\n4| }}");
    for old in [
        "let timeout = 3000;",
        "let time_out = 5000;",
        "let timeout=5000;",
        "fn run() {\r\n    let timeout = 3000;\r\n}",
    ] {
        assert_eq!(miss(&fixture, old, true), hint, "{old:?}");
    }
    assert_eq!(
        miss(&fixture, "終わり🐱abc", true),
        format!("{MISSING}\nclosest match\n4| }}\n5| 終わり🦀abc")
    );
    assert_eq!(miss(&fixture, "let timeout = 3000;", false), MISSING);
    assert_eq!(miss(&fixture, "abx", true), MISSING);
    assert_eq!(miss(&fixture, "completely unrelated", true), MISSING);
    fixture.cleanup();
}

/// The caller can use a quoted line as the next old text.
#[test]
fn a_tab_is_quoted_as_the_file_holds_it() {
    let fixture = Fixture::new("edit-close-tab", |dir| {
        let text = "func a() {\n\tif x {\n\t\ttimeout := 5000\n\t}\n}\n";
        fs::write(dir.join("a.txt"), text).unwrap();
        1
    });
    fixture.fork("feat");
    let hint = miss(&fixture, "\ttimeout := 3000", true);
    assert_eq!(
        hint,
        format!("{MISSING}\nclosest match\n2| \tif x {{\n3| \t\ttimeout := 5000\n4| \t}}")
    );
    let quoted = hint.lines().find_map(|line| line.strip_prefix("3| "));
    fixture
        .try_call(
            "file.edit",
            vec![
                ("branch", t("feat")),
                ("path", t("/a.txt")),
                ("oldText", t(quoted.unwrap())),
                ("newText", t("\t\ttimeout := 3000")),
            ],
        )
        .expect("the quoted line is in the file");
    fixture.cleanup();
}

/// The numbered lines leave line endings out, so a difference in them is
/// said in words. Otherwise the excerpt looks like the text just refused.
#[test]
fn different_line_endings_are_named() {
    let lf = "use x;\nfn run() {\n    let timeout = 5000;\n}\n";
    let old = "fn run() {\n    let timeout = 5000;\n}";
    let crlf = |text: &str| text.replace('\n', "\r\n");
    let excerpt = "1| use x;\n2| fn run() {\n3|     let timeout = 5000;";
    for (name, text, old, ending) in [
        ("edit-close-crlf", crlf(lf), old.to_owned(), "CRLF"),
        ("edit-close-lf", lf.to_owned(), crlf(old), "LF"),
    ] {
        let fixture = Fixture::new(name, |dir| {
            fs::write(dir.join("a.txt"), text).unwrap();
            1
        });
        fixture.fork("feat");
        assert_eq!(
            miss(&fixture, &old, true),
            format!("{MISSING}\nclosest match (its lines end in {ending})\n{excerpt}")
        );
        fixture.cleanup();
    }
}

#[test]
fn tied_or_excessive_hits_do_not_identify_a_location() {
    let text = format!(
        "timeout=5000\ntimeout=6000\nunique=5000\n{}\n",
        "uniq-----que=-----3000-----".repeat(40)
    );
    let fixture = Fixture::new("edit-close-tie", |dir| {
        fs::write(dir.join("a.txt"), text).unwrap();
        1
    });
    fixture.fork("feat");
    assert_eq!(miss(&fixture, "timeout=3000", true), MISSING);
    // An early good candidate cannot win when we exhaust the seed budget.
    assert_eq!(miss(&fixture, "unique=3000", true), MISSING);
    fixture.cleanup();
}

#[test]
fn one_seed_can_have_two_closest_start_or_end_positions() {
    let fixture = Fixture::new("edit-close-endpoints", |dir| {
        fs::write(dir.join("a.txt"), "\nabcde\n").unwrap();
        1
    });
    fixture.fork("feat");
    // Replacing X with the adjacent LF and deleting X cost one each.
    assert_eq!(miss(&fixture, "Xabcde", true), MISSING);
    assert_eq!(miss(&fixture, "abcdeX", true), MISSING);
    // Deleting either b gives the same span. There is only one location.
    assert_eq!(
        miss(&fixture, "abbcde", true),
        format!("{MISSING}\nclosest match\n1| \n2| abcde")
    );
    fixture.cleanup();
}

#[test]
fn an_excerpt_is_bounded_around_the_difference_and_safe_for_a_terminal() {
    let text = format!(
        "{}\n{}target=5000;\x1b[31m{}\n{}",
        "a".repeat(1024),
        "🐾".repeat(8192) + &"\x1b".repeat(48),
        "界".repeat(1024),
        "b".repeat(1024)
    );
    let fixture = Fixture::new("edit-close-crop", |dir| {
        fs::write(dir.join("a.txt"), &text).unwrap();
        1
    });
    fixture.fork("feat");
    let hint = miss(&fixture, "target=3000;", true);
    assert!(hint.contains("\n2| …"), "{hint}");
    assert!(hint.contains("target=5000;"), "{hint}");
    assert!(!hint.contains('\x1b'));
    assert!(hint.len() - MISSING.len() <= 512);
    fixture.cleanup();
}

#[test]
fn common_indentation_does_not_hide_a_unique_identifier() {
    let indent = " ".repeat(56);
    let actual = format!("{indent}return widget_count + 100;");
    let body = format!("{}{actual}\n", format!("{indent}return 0;\n").repeat(200));
    let fixture = Fixture::new("edit-close-common", |dir| {
        fs::write(dir.join("a.txt"), body).unwrap();
        1
    });
    fixture.fork("feat");
    let hint = miss(&fixture, &actual.replace("widget", "wIdget"), true);
    assert!(hint.ends_with(&format!("201| {actual}")), "{hint}");
    fixture.cleanup();
}

#[test]
fn overlapping_seeds_and_the_distance_and_length_limits() {
    // Only the second "aaa" anchors a match within one edit of "aaabbb".
    let body: String = (0..256)
        .map(|n| char::from_u32(0x4e00 + n).unwrap())
        .collect();
    let fixture = Fixture::new("edit-close-limits", |dir| {
        fs::write(dir.join("a.txt"), format!("aaaabXb\n{body}")).unwrap();
        1
    });
    fixture.fork("feat");
    assert!(miss(&fixture, "aaabbb", true).contains("1| aaaabXb"));
    let changed = |n, offset| {
        body.chars()
            .enumerate()
            .map(|(i, c)| {
                if i % 29 == offset && i / 29 < n {
                    'x'
                } else {
                    c
                }
            })
            .collect::<String>()
    };
    // At offset zero, skipping the first scalar costs as much as replacing it.
    assert_eq!(miss(&fixture, &changed(8, 0), true), MISSING);
    assert_eq!(miss(&fixture, &changed(9, 0), true), MISSING);
    // Move each substitution one scalar in to keep the closest span unique.
    assert!(miss(&fixture, &changed(8, 1), true).contains("2| 一"));
    assert_eq!(miss(&fixture, &changed(9, 1), true), MISSING);
    assert_eq!(miss(&fixture, &format!("{body}x"), true), MISSING);
    fixture.cleanup();
}

/// The first five seeds are damaged in every copy. Four survive, with
/// eight hits each. Only the last copy is within eight edits. A ninth
/// copy puts the unique winner beyond the verification budget.
#[test]
fn a_winner_at_the_hit_limit_must_be_proved_even_at_the_end_of_a_window() {
    let old: String = (0..256)
        .map(|n| char::from_u32(0x5000 + n).unwrap())
        .collect();
    let changes = [10, 12, 40, 42, 70, 72, 100, 130, 132];
    let changed = |n| {
        old.chars()
            .enumerate()
            .map(|(i, c)| if changes[..n].contains(&i) { 'X' } else { c })
            .collect::<String>()
    };
    let window = layerfs_overlay::READ_WINDOW;
    for (copies, size, show) in [
        (8, window, true),
        (9, window, false),
        (8, window + 1, false),
    ] {
        let rows = format!("{}\n", changed(9)).repeat(copies - 1);
        let last = changed(8);
        let pad = "_".repeat(size - rows.len() - last.len() - 2);
        let text = format!("{pad}\n{rows}{last}\n");
        let fixture = Fixture::new("edit-close-budget", |dir| {
            fs::write(dir.join("a.txt"), text).unwrap();
            1
        });
        fixture.fork("feat");
        let message = miss(&fixture, &old, true);
        if show {
            let prefix: String = last.chars().take(16).collect();
            assert!(message.contains(&format!("\n9| {prefix}")), "{message}");
            assert!(message.len() - MISSING.len() <= 512);
        } else {
            assert_eq!(message, MISSING);
        }
        fixture.cleanup();
    }
}

#[test]
fn no_full_preview_means_no_suggestion() {
    let text = format!("target=5000;\n{}", "z".repeat(1 << 20));
    let fixture = Fixture::new("edit-close-large", |dir| {
        fs::write(dir.join("a.txt"), &text).unwrap();
        1
    });
    fixture.fork("feat");
    assert_eq!(miss(&fixture, "target=3000;", true), MISSING);
    fixture.cleanup();
}
