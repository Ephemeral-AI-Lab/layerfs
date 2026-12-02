//! Panics in `dispatch::call_json` (layerfs-project#210): a read-only call
//! that has sent no event answers `Failed`, any other call answers `Unknown`
//! ("may have run"), and neither secrets in arguments nor panic payloads
//! leak into the refusal or the call log.
use layerfs_api::dispatch::table::{call as entry, opt, PROGRESS};
use layerfs_api::dispatch::{call_json, call_json_controlled};
use layerfs_api::{json, Calls, Client, Context, Families, Family, Kind, Outcome, SdkValue};
use std::collections::BTreeSet;
use std::sync::{atomic::AtomicBool, Arc};

fn panic_read(_ctx: &mut Context<'_>, _args: &SdkValue) -> Outcome {
    panic!("PANIC-PAYLOAD-SECRET-READ")
}

fn panic_write(_ctx: &mut Context<'_>, _args: &SdkValue) -> Outcome {
    panic!("PANIC-PAYLOAD-SECRET-WRITE")
}

fn panic_after_event(ctx: &mut Context<'_>, _args: &SdkValue) -> Outcome {
    let (_, events) = ctx.parts();
    events.phase("check", Some(0), Some(1), Vec::new());
    panic!("PANIC-PAYLOAD-SECRET-EVENT")
}

fn emit_once(ctx: &mut Context<'_>, _args: &SdkValue) -> Outcome {
    let (_, events) = ctx.parts();
    events.phase("check", Some(0), Some(1), Vec::new());
    Ok(SdkValue::map([("ok", SdkValue::Bool(true))]))
}

const CALLS: Calls = &[
    entry(
        "probe",
        "panic_read",
        &[],
        &[opt("secret", Kind::Text).redact()],
        "read-only call that panics",
        panic_read,
    )
    .unopened()
    .read_only(),
    entry(
        "probe",
        "panic_write",
        &[],
        &[opt("secret", Kind::Text).redact()],
        "mutating call that panics",
        panic_write,
    )
    .unopened(),
    entry(
        "probe",
        "panic_after_event",
        &[],
        &[PROGRESS],
        "read-only call that emits an event then panics",
        panic_after_event,
    )
    .unopened()
    .read_only(),
    entry(
        "probe",
        "emit_once",
        &[],
        &[PROGRESS],
        "read-only call that emits one event",
        emit_once,
    )
    .unopened()
    .read_only(),
];

fn probe_calls() -> Calls {
    CALLS
}

const FAMILIES: Families = &[Family {
    name: "probe",
    list: probe_calls,
}];

fn tempdir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-panic-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn call_json_catches_panics_with_worker_rule_and_no_secret_leak() {
    let _env = crate::env_lock();
    std::env::remove_var("LAYERFS_LOGS");
    std::env::remove_var("LAYERFS_LOGS_TAG");
    let root = tempdir("rules");
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let _ = layerfs_api::home::open(&home).unwrap();

    // 1. Read-only before any event -> Failed
    let mut events = Vec::new();
    let raw = call_json(
        FAMILIES,
        Some(&root),
        None,
        "probe.panic_read",
        r#"{"secret":"ARG-SECRET-READ"}"#,
        &mut |e| events.push(e),
        Client::Node,
    );
    assert!(events.is_empty());
    let parsed = json::parse(&raw).unwrap();
    let refused = parsed.get("refused").expect("refused answer");
    assert_eq!(refused.get_text("error"), Some("Failed"), "{raw}");
    let message = refused.get_text("message").unwrap();
    assert!(message.contains("probe.panic_read panicked"), "{message}");
    assert!(message.contains("changed nothing"), "{message}");
    assert!(!raw.contains("PANIC-PAYLOAD-SECRET"), "{raw}");
    assert!(!raw.contains("ARG-SECRET"), "{raw}");

    // 2. Read-only with detail: true preserves long refusal shape
    let raw_detail = call_json(
        FAMILIES,
        Some(&root),
        None,
        "probe.panic_read",
        r#"{"detail":true}"#,
        &mut |_| {},
        Client::Node,
    );
    let parsed_detail = json::parse(&raw_detail).unwrap();
    let refused_detail = parsed_detail.get("refused").unwrap();
    assert_eq!(refused_detail.get_text("error"), Some("Failed"));
    assert!(refused_detail.get("fix").is_some(), "{raw_detail}");
    assert!(refused_detail.get("detail").is_some(), "{raw_detail}");

    // 3. Read-only AFTER an event -> Unknown ("may have run")
    let mut events = Vec::new();
    let raw = call_json(
        FAMILIES,
        Some(&root),
        None,
        "probe.panic_after_event",
        "{}",
        &mut |e| events.push(e),
        Client::Node,
    );
    assert_eq!(events.len(), 1);
    let parsed = json::parse(&raw).unwrap();
    let refused = parsed.get("refused").unwrap();
    assert_eq!(refused.get_text("error"), Some("Unknown"), "{raw}");
    let message = refused.get_text("message").unwrap();
    assert!(message.contains("may have run"), "{message}");
    assert!(!raw.contains("PANIC-PAYLOAD-SECRET"), "{raw}");

    // 4. Read-only where the event sink itself panics -> Unknown
    let raw = call_json(
        FAMILIES,
        Some(&root),
        None,
        "probe.emit_once",
        "{}",
        &mut |_| panic!("SINK-SECRET"),
        Client::Node,
    );
    let parsed = json::parse(&raw).unwrap();
    let refused = parsed.get("refused").unwrap();
    assert_eq!(refused.get_text("error"), Some("Unknown"), "{raw}");
    assert!(!raw.contains("SINK-SECRET"), "{raw}");

    // 5. Mutating call before any event -> Unknown ("may have run")
    let raw = call_json(
        FAMILIES,
        Some(&root),
        None,
        "probe.panic_write",
        r#"{"secret":"ARG-SECRET-WRITE"}"#,
        &mut |_| {},
        Client::Node,
    );
    let parsed = json::parse(&raw).unwrap();
    let refused = parsed.get("refused").unwrap();
    assert_eq!(refused.get_text("error"), Some("Unknown"), "{raw}");
    let message = refused.get_text("message").unwrap();
    assert!(message.contains("may have run"), "{message}");
    assert!(!raw.contains("PANIC-PAYLOAD-SECRET"), "{raw}");
    assert!(!raw.contains("ARG-SECRET"), "{raw}");

    // 6. Cancellable path (call_json_controlled) applies the exact same panic guard
    let cancel = Arc::new(AtomicBool::new(false));
    let raw = call_json_controlled(
        FAMILIES,
        Some(&root),
        None,
        "probe.panic_read",
        r#"{"secret":"ARG-SECRET-CTRL"}"#,
        &mut |_| {},
        (Client::Node, Some(Arc::clone(&cancel))),
    );
    let parsed = json::parse(&raw).unwrap();
    let refused = parsed.get("refused").unwrap();
    assert_eq!(refused.get_text("error"), Some("Failed"), "{raw}");
    assert!(!raw.contains("SECRET"), "{raw}");

    let raw = call_json_controlled(
        FAMILIES,
        Some(&root),
        None,
        "probe.panic_write",
        r#"{"secret":"ARG-SECRET-CTRL"}"#,
        &mut |_| {},
        (Client::Node, Some(cancel)),
    );
    let parsed = json::parse(&raw).unwrap();
    let refused = parsed.get("refused").unwrap();
    assert_eq!(refused.get_text("error"), Some("Unknown"), "{raw}");
    assert!(!raw.contains("SECRET"), "{raw}");

    // Call log holds no secrets or panic payloads
    let log = std::fs::read_to_string(layerfs_api::home::paths::calls_file(&home)).unwrap();
    assert!(!log.contains("PANIC-PAYLOAD-SECRET"), "{log}");
    assert!(!log.contains("ARG-SECRET"), "{log}");
    assert!(!log.contains("SINK-SECRET"), "{log}");
    assert!(log.contains("\"outcome\":\"Failed\""), "{log}");
    assert!(log.contains("\"outcome\":\"Unknown\""), "{log}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn table_read_only_classification_separates_reads_from_mutations() {
    let read_only = [
        "home.get",
        "home.log",
        "project.list",
        "project.get",
        "project.stats",
        "project.verify",
        "branch.list",
        "branch.get",
        "commit.list",
        "commit.get",
        "commit.diff",
        "file.read",
        "file.stat",
        "file.list",
        "file.glob",
        "file.grep",
        "file.history",
        "file.blame",
        "sandbox.list",
        "sandbox.files",
        "sandbox.log",
        "sandbox.tree",
        "workspace.list",
        "workspace.status",
        "workspace.changes",
        "machine.images",
        "machine.stats",
        "machine.files",
        "machine.log",
        "machine.tree",
        "store.list",
        "store.tree",
        "store.verify",
        "backup.list",
        "backup.doctor",
    ];
    let mutating = [
        "home.doctor",
        "home.init",
        "home.clear_log",
        "home.move",
        "project.doctor",
        "project.init",
        "project.export",
        "project.delete",
        "project.hide_path",
        "branch.fork",
        "branch.merge",
        "branch.publish",
        "branch.remove",
        "file.write",
        "file.edit",
        "file.rm",
        "file.mkdir",
        "file.mv",
        "file.cp",
        "file.apply",
        "sandbox.get",
        "sandbox.doctor",
        "sandbox.create",
        "sandbox.remove",
        "workspace.doctor",
        "workspace.mount",
        "workspace.exec",
        "workspace.cancel",
        "workspace.commit",
        "workspace.unmount",
        "machine.list",
        "machine.get",
        "machine.doctor",
        "machine.load_image",
        "machine.prune",
        "machine.start",
        "machine.stop",
        "machine.create",
        "machine.remove",
        "machine.update",
        "store.get",
        "store.doctor",
        "store.create",
        "store.connect",
        "store.disconnect",
        "store.attach",
        "store.detach",
        "store.move",
        "store.remove",
        "store.compact",
        "store.upgrade",
        "store.repair_mount_holders",
        "backup.connect",
        "backup.disconnect",
        "backup.create",
        "backup.restore",
        "backup.test_write",
    ];

    for name in read_only {
        let spec = layerfs_api::find(name).unwrap_or_else(|| panic!("missing {name}"));
        assert!(spec.read_only, "{name} should be read_only");
    }

    for name in mutating {
        let spec = layerfs_api::find(name).unwrap_or_else(|| panic!("missing {name}"));
        assert!(!spec.read_only, "{name} must not be read_only");
    }

    let expected: BTreeSet<String> = read_only
        .into_iter()
        .chain(mutating)
        .map(str::to_owned)
        .collect();
    let actual: BTreeSet<String> = layerfs_api::calls().into_iter().map(|c| c.name()).collect();
    assert_eq!(actual, expected, "every table entry must be classified");
}
