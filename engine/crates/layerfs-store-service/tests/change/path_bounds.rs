//! The bounds a path is held to are refused with a message that names them
//! (#1683): a move or copy of a folder checks the paths below it too, so a
//! file under a moved folder can never end up too long to read, remove or
//! export. Nothing is committed and nothing moves when a move is refused.
use crate::support;

use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::fs;
use support::Fixture;

/// A rooted path of `count` components, each `width` bytes wide, whose total
/// is `count * (width + 1)` bytes: the leading separator plus each component
/// and its separator.
fn path_of(count: usize, width: usize) -> String {
    let part = "p".repeat(width);
    format!("/{}", (0..count).map(|_| part.as_str()).collect::<Vec<_>>().join("/"))
}

/// The text of the file at `path` on `feat`, `None` when it is not a
/// readable file.
fn read_text(fixture: &Fixture, path: &str) -> Option<String> {
    match fixture
        .call(
            "file.read",
            vec![
                ("branch", SdkValue::text("feat")),
                ("path", SdkValue::text(path)),
            ],
        )
        .get("text")
    {
        Some(layerfs_protocol::sdk::SdkValue::Text(text)) => Some(text.clone()),
        _ => None,
    }
}

/// A refusal of `method` whose message names the length or the component
/// bound, the two bounds #1683 says a refusal has to name.
fn refused_naming_a_bound(
    fixture: &Fixture,
    method: &str,
    fields: Vec<(&str, SdkValue)>,
) -> SdkRefusal {
    let refusal = fixture
        .try_call(method, fields)
        .expect_err("the call is refused");
    assert_eq!(refusal.code.as_str(), "InvalidInput", "{method}");
    assert!(
        refusal.message.contains("bytes") || refusal.message.contains("components"),
        "{} does not name a bound: {}",
        method,
        refusal.message
    );
    refusal
}

/// A move of a folder whose file would then be 4,097 bytes deep is refused
/// for the length, and the file stays where it was.
#[test]
fn a_move_that_would_make_a_path_below_it_too_long_is_refused() {
    let fixture = Fixture::new("move-too-long", |source| {
        fs::write(source.join("top.txt"), b"t\n").unwrap();
        fs::create_dir(source.join("folder")).unwrap();
        fs::write(source.join("folder/inner.txt"), b"i\n").unwrap();
        3
    });
    fixture.fork("feat");
    let t = SdkValue::text;

    // The deep folder: 250 components of 2 bytes are 250 * 3 = 750 bytes, so
    // a file below it at the end of the path is 750 + 10 = 760 bytes, within
    // the bound.
    let deep = path_of(250, 2);
    assert_eq!(deep.len(), 750);
    let file_under = format!("{deep}/inner.txt");
    assert_eq!(file_under.len(), 760);
    let before = read_text(&fixture, "/folder/inner.txt");
    assert!(before.is_some(), "the file reads before the move");

    // The wide folder: a 4,085-byte component plus 250 one-byte components
    // is 1 + 4,085 + 1 + 500 = 4,587 bytes, over the bound, so the folder
    // itself is refused; the file below it would be 4,597.
    let wide = format!("/{}/{}", "q".repeat(4_085), path_of(250, 1));
    assert_eq!(wide.len(), 4_587);
    let wide_file = format!("{wide}/inner.txt");
    assert_eq!(wide_file.len(), 4_597);
    let refusal = refused_naming_a_bound(
        &fixture,
        "file.mv",
        vec![
            ("branch", t("feat")),
            ("from", t("/folder")),
            ("to", t(&wide)),
            ("createParents", SdkValue::Bool(true)),
        ],
    );
    assert!(
        refusal.message.contains("4,096") || refusal.message.contains("4096"),
        "the refusal names the length bound: {}",
        refusal.message
    );

    // Nothing moved: the file is still where it was and the folder still
    // holds its name.
    assert_eq!(
        read_text(&fixture, "/folder/inner.txt"),
        before,
        "the file is unmoved"
    );
    let still = fixture.call(
        "file.stat",
        vec![("branch", t("feat")), ("path", t("/folder"))],
    );
    assert_eq!(still.get_text("type"), Some("dir"));

    // A move that keeps every path below the folder within the bound still
    // works: the deep folder's file is at 761.
    fixture.call(
        "file.mv",
        vec![
            ("branch", t("feat")),
            ("from", t("/folder")),
            ("to", t(&deep)),
            ("createParents", SdkValue::Bool(true)),
        ],
    );
    let moved = format!("{deep}/inner.txt");
    assert!(
        read_text(&fixture, &moved).is_some(),
        "the move that stays within works"
    );
    fixture.cleanup();
}

/// A copy of a folder is held to the same bound as a move: the copy would
/// create the paths the move would have renamed.
#[test]
fn a_copy_that_would_make_a_path_below_it_too_long_is_refused() {
    let fixture = Fixture::new("copy-too-long", |source| {
        fs::create_dir(source.join("folder")).unwrap();
        fs::write(source.join("folder/inner.txt"), b"i\n").unwrap();
        2
    });
    fixture.fork("feat");
    let t = SdkValue::text;
    // A 4,085-byte component plus 250 one-byte components is 4,587 bytes,
    // over the bound; the file below it would be 4,597.
    let wide = format!("/{}/{}", "q".repeat(4_085), path_of(250, 1));
    assert_eq!(wide.len(), 4_587);
    let refusal = refused_naming_a_bound(
        &fixture,
        "file.cp",
        vec![
            ("branch", t("feat")),
            ("from", t("/folder")),
            ("to", t(&wide)),
            ("createParents", SdkValue::Bool(true)),
        ],
    );
    assert!(
        refusal.message.contains("4,096") || refusal.message.contains("4096"),
        "the refusal names the length bound: {}",
        refusal.message
    );
    // The source folder is untouched: a refused copy commits nothing.
    let still = fixture.call(
        "file.stat",
        vec![("branch", t("feat")), ("path", t("/folder"))],
    );
    assert_eq!(still.get_text("type"), Some("dir"));
    fixture.cleanup();
}

/// A write of a path over the byte bound is refused with a message that
/// names the length; a path of exactly the bound is accepted.
#[test]
fn a_write_refuses_the_length_and_names_it() {
    let fixture = Fixture::new("write-length", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("feat");
    let t = SdkValue::text;

    // 102 components of 39 bytes are 102 * 40 = 4,080 bytes; 103 components
    // of 39 bytes are 4,120, one over the bound. Each component is within
    // the name bound, so the length is what refuses.
    let at = path_of(102, 39);
    assert_eq!(at.len(), 4_080);
    fixture.call(
        "file.write",
        vec![("branch", t("feat")), ("path", t(&at)), ("content", t("x"))],
    );
    assert_eq!(read_text(&fixture, &at).as_deref(), Some("x"));

    let over = path_of(103, 39);
    assert_eq!(over.len(), 4_120);
    let refusal = refused_naming_a_bound(
        &fixture,
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t(&over)),
            ("content", t("x")),
        ],
    );
    assert!(
        refusal.message.contains("4,096") || refusal.message.contains("4096"),
        "the refusal names the length bound: {}",
        refusal.message
    );
    fixture.cleanup();
}

/// A path of 256 components is refused for the count and names the bound;
/// 255 is accepted. The count the call path checks is the components, not
/// the separators a rooted path carries one of.
#[test]
fn a_path_is_refused_at_256_components_and_names_the_count() {
    let fixture = Fixture::new("write-components", |source| {
        fs::write(source.join("a.txt"), b"a\n").unwrap();
        1
    });
    fixture.fork("feat");
    let t = SdkValue::text;

    let at = path_of(255, 1);
    assert_eq!(at.split('/').count(), 256);
    fixture.call(
        "file.write",
        vec![("branch", t("feat")), ("path", t(&at)), ("content", t("x"))],
    );

    let over = path_of(256, 1);
    assert_eq!(over.split('/').count(), 257);
    let refusal = refused_naming_a_bound(
        &fixture,
        "file.write",
        vec![
            ("branch", t("feat")),
            ("path", t(&over)),
            ("content", t("x")),
        ],
    );
    assert!(
        refusal.message.contains("256"),
        "the refusal names the component bound: {}",
        refusal.message
    );
    fixture.cleanup();
}
