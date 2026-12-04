//! The readable doctor form (`--text`, layerfs-project#227 §3.2) and the
//! status `--fail-on` compares, from an answer alone: one line per node that
//! is not `ok`, worst first (`doctor.worst_first`: error, warning,
//! not_checked, notice) and in the answer's order within one status, each
//! with its id, status, check and message, then its fix; a `not_checked`
//! node says what blocked it or why; the count line last. The status is the
//! worst of every node's own and rollup status, in either form.
use layerfs_api::{FailOn, Status};
use layerfs_cli::output::{doctor_status, doctor_text};
use layerfs_protocol::sdk::SdkValue;

fn t(text: &str) -> SdkValue {
    SdkValue::text(text)
}

fn node(kind: &str, name: &str, status: &str, check: &str) -> SdkValue {
    SdkValue::map([
        (kind, t(name)),
        ("id", t(&format!("{kind}:{name}"))),
        ("status", t(status)),
        ("check", t(check)),
        ("message", t(&format!("{check} message"))),
    ])
}

fn with(node: SdkValue, pairs: Vec<(&str, SdkValue)>) -> SdkValue {
    let SdkValue::Map(mut fields) = node else {
        unreachable!()
    };
    fields.extend(
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value)),
    );
    SdkValue::Map(fields)
}

/// A home with a notice machine, an error and a warning sandbox under it,
/// a blocked daemon, a timed-out Store and an error Store.
fn answer() -> SdkValue {
    let fix = SdkValue::map([(
        "steps",
        SdkValue::List(vec![SdkValue::map([(
            "argv",
            SdkValue::List(vec![t("layerfs"), t("sandbox"), t("start"), t("my box")]),
        )])]),
    )]);
    let daemon = with(
        node("daemon", "sb/shop", "not_checked", "daemon.answer"),
        vec![(
            "blocked_by",
            SdkValue::map([("sandbox", t("sb")), ("status", t("error"))]),
        )],
    );
    let sandbox = with(
        node("sandbox", "sb", "error", "sandbox.runtime"),
        vec![("remedy", fix), ("daemons", SdkValue::List(vec![daemon]))],
    );
    let machine = with(
        node("machine", "docker", "notice", "machine.provider"),
        vec![(
            "sandboxes",
            SdkValue::List(vec![
                sandbox,
                node("sandbox", "other", "warning", "sandbox.network"),
            ]),
        )],
    );
    let slow = with(
        node("store", "slow", "not_checked", "store.connection"),
        vec![("reason", t("timeout"))],
    );
    let broken = with(
        node("store", "broken", "error", "store.format"),
        vec![("fix", t("layerfs store upgrade broken"))],
    );
    SdkValue::map([
        ("id", t("home")),
        ("status", t("ok")),
        (
            "rollup",
            SdkValue::map([("status", t("error")), ("ok", SdkValue::Int(1))]),
        ),
        ("machines", SdkValue::List(vec![machine])),
        ("stores", SdkValue::List(vec![slow, broken])),
    ])
}

#[test]
fn text_lines_are_worst_first_with_their_fix_and_the_counts_last() {
    let text = doctor_text(&answer());
    let lines: Vec<&str> = text.lines().collect();
    let ids: Vec<&str> = (lines.iter())
        .map(|line| line.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "sandbox:sb",
            "store:broken",
            "sandbox:other",
            "daemon:sb/shop",
            "store:slow",
            "machine:docker",
            "counts:",
        ],
        "{text}"
    );
    let words: Vec<&str> = lines[0].split_whitespace().collect();
    assert_eq!(&words[1..3], ["error", "sandbox.runtime:"], "{text}");
    // a remedy's words are one shell line, quoted where they must be
    assert!(
        lines[0].ends_with("fix: layerfs sandbox start 'my box'"),
        "{text}"
    );
    assert!(
        lines[1].ends_with("fix: layerfs store upgrade broken"),
        "{text}"
    );
    assert!(!lines[2].contains("fix:"), "{text}");
    assert!(
        lines[3].ends_with("daemon.answer: blocked by sandbox:sb (error)"),
        "{text}"
    );
    assert!(lines[4].ends_with("store.connection: timeout"), "{text}");
    // the columns line up
    let column = lines[0].find("error").unwrap();
    let statuses = [
        "error",
        "error",
        "warning",
        "not_checked",
        "not_checked",
        "notice",
    ];
    for (line, status) in lines.iter().zip(statuses) {
        assert!(line[column..].starts_with(status), "{text}");
    }
    assert!(
        lines[6].ends_with("counts: 2 error, 1 warning, 2 not_checked, 1 notice, 1 ok"),
        "{text}"
    );
}

#[test]
fn a_clean_answer_is_one_ok_line_and_the_counts() {
    let clean = SdkValue::map([("id", t("home")), ("status", t("ok"))]);
    let text = doctor_text(&clean);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].starts_with("ok"), "{text}");
    assert!(lines[1].ends_with("counts: 1 ok"), "{text}");
    assert_eq!(doctor_status(&clean), Status::Ok);
    // a short form's `{"ok":true}` is ok too
    let short = SdkValue::map([("ok", SdkValue::Bool(true))]);
    assert_eq!(doctor_status(&short), Status::Ok);
}

#[test]
fn a_daemons_unread_workspace_list_counts_as_not_checked() {
    let answer = SdkValue::map([
        ("id", t("daemon:sb/shop")),
        ("status", t("ok")),
        ("workspaces_not_listed", SdkValue::Bool(true)),
    ]);
    let text = doctor_text(&answer);
    assert!(
        text.starts_with("daemon:sb/shop  not_checked  workspaces were not listed"),
        "{text}"
    );
    assert!(
        text.ends_with(
            "counts: 1 not_checked, 1 ok
"
        ),
        "{text}"
    );
    assert_eq!(doctor_status(&answer), Status::NotChecked);
}

#[test]
fn fail_on_compares_the_worst_status_of_either_form() {
    assert_eq!(doctor_status(&answer()), Status::Error);
    // a rollup alone says the subtree's worst
    let rolled = SdkValue::map([
        ("id", t("home")),
        ("status", t("ok")),
        ("rollup", SdkValue::map([("status", t("warning"))])),
    ]);
    assert_eq!(doctor_status(&rolled), Status::Warning);
    // a short form holds only the path to what is not ok
    let short = SdkValue::map([
        ("id", t("home")),
        (
            "stores",
            SdkValue::List(vec![with(
                node("store", "slow", "not_checked", "store.connection"),
                vec![("reason", t("timeout"))],
            )]),
        ),
    ]);
    assert_eq!(doctor_status(&short), Status::NotChecked);
    let expected = [
        // (status, never, error, warning, not_checked)
        (Status::Ok, [false, false, false, false]),
        (Status::Notice, [false, false, false, false]),
        (Status::NotChecked, [false, false, false, true]),
        (Status::Warning, [false, false, true, true]),
        (Status::Error, [false, true, true, true]),
    ];
    for (status, fails) in expected {
        for (fail_on, fails) in FailOn::ALL.iter().zip(fails) {
            assert_eq!(
                fail_on.fails(status),
                fails,
                "{} {status:?}",
                fail_on.word()
            );
        }
    }
    let words: Vec<&str> = FailOn::ALL.iter().map(|f| f.word()).collect();
    assert_eq!(words, ["never", "error", "warning", "not_checked"]);
    assert_eq!(FailOn::default(), FailOn::Never);
    assert!(FailOn::named("sometimes").is_none());
}
