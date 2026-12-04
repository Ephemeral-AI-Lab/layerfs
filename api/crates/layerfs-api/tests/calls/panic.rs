//! A panic in a call ends at the dispatcher (layerfs-project#210): the
//! call is refused `Unknown`, as what it changed is not known; its line
//! goes to the call log as any refusal's does; and the caller's own thread
//! runs its next call. A test family has the panicking call: it writes its
//! marker, then panics.
use layerfs_api::dispatch::{self, table, Client, Context, Family, Kind};
use layerfs_api::Call;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

use table::{a, call};

const FAMILY: [Family; 1] = [Family {
    name: "test",
    list: calls,
}];

static CALLS: [Call; 2] = [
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
];

fn calls() -> &'static [Call] {
    &CALLS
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
