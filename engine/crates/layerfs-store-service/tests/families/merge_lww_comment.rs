//! #1149: a `/.lww` rule with a trailing `# note` keeps gitignore's reading
//! (the note is part of its pattern, so the rule matches nothing), but a
//! merge whose conflicts it left says so: the Conflict message names the
//! rule and its detail lists it as `lwwComments`. The same rule with its
//! note on a line of its own decides the path, and a merge with no such
//! rule says nothing of comments.
use crate::support::{write, Fixture};
use layerfs_protocol::sdk::SdkValue;
use std::fs;

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// A project whose `/.lww` is `rules`, Branches `a` and `b` each changing
/// `/a.json` and `/b.txt` their own way, and their merge's answer.
fn merged(label: &str, rules: &'static str) -> Result<SdkValue, layerfs_protocol::sdk::SdkRefusal> {
    let fixture = Fixture::new(label, |source| {
        fs::write(source.join(".lww"), rules).unwrap();
        fs::write(source.join("a.json"), "base\n").unwrap();
        2
    });
    fixture.fork("a");
    fixture.fork("b");
    fixture.apply("a", vec![write("/a.json", "ours\n")]);
    fixture.apply("b", vec![write("/a.json", "theirs\n")]);
    let answer = fixture.try_call(
        "branch.merge",
        vec![("branch", text("a")), ("with", text("b"))],
    );
    fixture.cleanup();
    answer
}

#[test]
fn a_conflict_names_a_rule_whose_trailing_comment_is_its_pattern() {
    let refused = merged("lww-trailing", "*.json # take newer\n").unwrap_err();
    assert_eq!(refused.code, "Conflict");
    assert!(
        refused.message.ends_with(
            "; /.lww rule `*.json # take newer` holds a `#` after whitespace, which is part of \
             its pattern: a comment must be a whole line"
        ),
        "{}",
        refused.message
    );
    assert_eq!(
        refused.detail.get("lwwComments"),
        Some(&SdkValue::List(vec![text("*.json # take newer")]))
    );
}

#[test]
fn a_whole_line_comment_decides_and_a_plain_conflict_says_nothing_of_comments() {
    let answer = merged("lww-whole-line", "# take newer\n*.json\n").unwrap();
    let Some(SdkValue::List(lww)) = answer.get("lww") else {
        panic!("{answer:?}")
    };
    assert_eq!(lww.len(), 1, "{answer:?}");

    let refused = merged("lww-none", "*.lock\n").unwrap_err();
    assert_eq!(refused.code, "Conflict");
    assert!(
        refused.message.ends_with("nothing changed"),
        "{}",
        refused.message
    );
    assert_eq!(
        refused.detail.get("lwwComments"),
        Some(&SdkValue::List(Vec::new()))
    );
}
