//! A panic in a call ends at the dispatcher (layerfs-project#210): the
//! call is refused `Unknown`, as what it changed is not known; its line
//! goes to the call log as any refusal's does; and the caller's own thread
//! runs its next call. A test family has the panicking call: it writes its
//! marker, then panics. A panic outside that guard and one in a front
//! end's own event callback leave the same answer.
use layerfs_api::dispatch::{self, table, Client, Context, Family, Kind};
use layerfs_api::Call;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

use table::{a, call, PROGRESS};

const FAMILY: [Family; 1] = [Family {
    name: "test",
    list: calls,
}];

/// A family whose list panics: the call log line's start reads it, before
/// the dispatcher's own guard is armed.
static PANICKING: [Family; 1] = [Family {
    name: "test",
    list: panicking_list,
}];

static CALLS: [Call; 3] = [
    call(
        "test",
        "boom",
        &[a("path", Kind::Text)],
        &[],
        "writes its marker, then panics",
        boom,
    )
    .unopened(),
    call(
        "test",
        "there",
        &[a("path", Kind::Text)],
        &[],
        "says whether its marker is there",
        there,
    )
    .unopened(),
    call(
        "test",
        "progress",
        &[],
        &[PROGRESS],
        "emits one event",
        |ctx, _| {
            ctx.parts().1.phase("ticking", None, None, Vec::new());
            Ok(SdkValue::Bool(true))
        },
    )
    .unopened(),
];

fn calls() -> &'static [Call] {
    &CALLS
}

fn panicking_list() -> &'static [Call] {
    panic!("the family's list panicked")
}

fn boom(_: &mut Context<'_>, args: &SdkValue) -> Outcome {
    std::fs::write(marker(args), b"written").unwrap();
    panic!("boom after writing");
}

fn there(_: &mut Context<'_>, args: &SdkValue) -> Outcome {
    Ok(SdkValue::Bool(marker(args).exists()))
}

fn marker(args: &SdkValue) -> PathBuf {
    PathBuf::from(args.get_text("path").unwrap())
}

fn tempdir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-panic-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every line of the call log, oldest first.
fn lines(home: &Path) -> Vec<SdkValue> {
    std::fs::read_to_string(layerfs_api::home::paths::calls_file(home))
        .unwrap()
        .lines()
        .map(|line| layerfs_api::json::parse(line).unwrap())
        .collect()
}

fn words(line: &SdkValue, name: &str) -> Vec<String> {
    match line.get(name) {
        Some(SdkValue::List(words)) => words
            .iter()
            .map(|word| match word {
                SdkValue::Text(text) => text.clone(),
                other => panic!("{name} word {other:?}"),
            })
            .collect(),
        other => panic!("no {name}: {other:?}"),
    }
}

#[test]
fn panicked_call_is_unknown_and_the_next_call_runs() {
    let _env = crate::env_lock();
    std::env::remove_var("LAYERFS_LOGS");
    std::env::remove_var("LAYERFS_LOGS_TAG");
    let home = tempdir();
    let root = crate::root::made(&home);
    let marker = home.join("marker");
    let path = marker.display().to_string();
    let args = || SdkValue::map([("path", SdkValue::text(path.clone()))]);
    let json = |fields: [(&str, SdkValue); 3]| layerfs_api::json::print(&SdkValue::map(fields));
    let refused = "test.boom panicked; whether it changed anything is not known";

    // the call wrote, then panicked: refused Unknown, and its write stays
    let panic = dispatch::call(&FAMILY, Some(root), "test.boom", args(), &mut |_| {}).unwrap_err();
    assert_eq!(panic.code, "Unknown");
    assert_eq!(panic.message, refused);
    assert!(marker.exists(), "the call ran before it panicked");

    // the same thread runs its next call
    assert_eq!(
        dispatch::call(&FAMILY, Some(root), "test.there", args(), &mut |_| {}).unwrap(),
        SdkValue::Bool(true)
    );

    // the Node front end's answer, in both forms
    assert_eq!(
        dispatch::call_json(
            &FAMILY,
            Some(root),
            None,
            "test.boom",
            &layerfs_api::json::print(&args()),
            &mut |_| {},
            Client::Node
        ),
        format!(r#"{{"refused":{{"error":"Unknown","message":"{refused}"}}}}"#)
    );
    assert_eq!(
        dispatch::call_json(
            &FAMILY,
            Some(root),
            None,
            "test.boom",
            &json([
                ("path", SdkValue::text(path.clone())),
                ("detail", SdkValue::Bool(true)),
                ("log_tag", SdkValue::text("panicked")),
            ]),
            &mut |_| {},
            Client::Node
        ),
        format!(
            r#"{{"refused":{{"error":"Unknown","message":"{refused}","fix":null,"detail":null}}}}"#
        )
    );

    // each call has its line; the panic's lines name the refusal
    let lines = lines(root);
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines
            .iter()
            .map(|line| line.get_text("outcome"))
            .collect::<Vec<_>>(),
        [
            Some("Unknown"),
            Some("ok"),
            Some("Unknown"),
            Some("Unknown")
        ]
    );
    let tagged: Vec<_> = lines
        .iter()
        .filter(|line| line.get("tag").is_some())
        .collect();
    assert_eq!(tagged.len(), 1);
    assert_eq!(words(tagged[0], "argv")[..2], ["test", "boom"]);
    assert_eq!(tagged[0].get_text("client"), Some("node"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn unknown_panic_json_is_a_wrapped_refusal_in_the_form_asked() {
    let refused = " panicked; whether it changed anything is not known";
    let short =
        |name: &str| format!(r#"{{"refused":{{"error":"Unknown","message":"{name}{refused}"}}}}"#);
    let long = |name: &str| {
        format!(
            r#"{{"refused":{{"error":"Unknown","message":"{name}{refused}","fix":null,"detail":null}}}}"#
        )
    };

    assert_eq!(
        dispatch::unknown_panic_json("test.boom", r#"{"path":"/marker"}"#),
        short("test.boom")
    );
    assert_eq!(
        dispatch::unknown_panic_json("test.boom", r#"{"detail":true,"log_tag":"panicked"}"#),
        long("test.boom")
    );
    assert_eq!(
        dispatch::unknown_panic_json("test.boom", r#"{"detail":false}"#),
        short("test.boom")
    );

    // arguments that cannot be read ask for nothing
    assert_eq!(
        dispatch::unknown_panic_json("test.boom", r#"{"detail":tru"#),
        short("test.boom")
    );
    assert_eq!(
        dispatch::unknown_panic_json("test.boom", ""),
        short("test.boom")
    );

    // quotes, backslashes and control characters, as the library prints them
    assert_eq!(
        dispatch::unknown_panic_json("\"a\\b\n\r\t\u{1}", r#"{"detail":true}"#),
        r#"{"refused":{"error":"Unknown","message":"\"a\\b\n\r\t\u0001 panicked; whether it changed anything is not known","fix":null,"detail":null}}"#
    );
    assert_eq!(
        dispatch::unknown_panic_json("日本語", ""),
        r#"{"refused":{"error":"Unknown","message":"日本語 panicked; whether it changed anything is not known"}}"#
    );

    // a front end's own refusal text, for the same refusal
    assert_eq!(
        dispatch::unknown_panic_json("test.boom", r#"{"detail":true}"#),
        dispatch::not_run(
            "Unknown",
            "test.boom panicked; whether it changed anything is not known",
            true
        )
    );
}

#[test]
fn a_panic_outside_the_guard_is_the_same_unknown_text() {
    let _env = crate::env_lock();
    let refused = "test.boom panicked; whether it changed anything is not known";
    let short = format!(r#"{{"refused":{{"error":"Unknown","message":"{refused}"}}}}"#);
    let long = format!(
        r#"{{"refused":{{"error":"Unknown","message":"{refused}","fix":null,"detail":null}}}}"#
    );

    // the family's list unwinds before the call, past the dispatcher's guard
    assert_eq!(
        dispatch::call_json(
            &PANICKING,
            None,
            None,
            "test.boom",
            r#"{"path":"/marker"}"#,
            &mut |_| {},
            Client::Node
        ),
        short
    );
    assert_eq!(
        dispatch::call_json(
            &PANICKING,
            None,
            None,
            "test.boom",
            r#"{"path":"/marker","detail":true}"#,
            &mut |_| {},
            Client::Node
        ),
        long
    );

    // arguments that cannot be read refuse early, through the same list
    assert_eq!(
        dispatch::call_json(
            &PANICKING,
            None,
            None,
            "test.boom",
            "{",
            &mut |_| {},
            Client::Node
        ),
        short
    );
}

#[test]
fn a_panic_in_the_events_callback_is_unknown_and_logged() {
    let _env = crate::env_lock();
    std::env::remove_var("LAYERFS_LOGS");
    std::env::remove_var("LAYERFS_LOGS_TAG");
    let home = tempdir();
    let root = crate::root::made(&home);
    let refused = "test.progress panicked; whether it changed anything is not known";

    // the call's own event stream reaches the front end's callback inside
    // the dispatcher's guard: refused Unknown, in both forms
    assert_eq!(
        dispatch::call_json(
            &FAMILY,
            Some(root),
            None,
            "test.progress",
            "{}",
            &mut |_| panic!("the events callback panicked"),
            Client::Node
        ),
        format!(r#"{{"refused":{{"error":"Unknown","message":"{refused}"}}}}"#)
    );
    assert_eq!(
        dispatch::call_json(
            &FAMILY,
            Some(root),
            None,
            "test.progress",
            r#"{"detail":true}"#,
            &mut |_| panic!("the events callback panicked"),
            Client::Node
        ),
        format!(
            r#"{{"refused":{{"error":"Unknown","message":"{refused}","fix":null,"detail":null}}}}"#
        )
    );

    // and each is logged as any refusal is
    let lines = lines(root);
    assert_eq!(lines.len(), 2);
    assert!(lines
        .iter()
        .all(|line| line.get_text("outcome") == Some("Unknown")));
    std::fs::remove_dir_all(home).unwrap();
}
