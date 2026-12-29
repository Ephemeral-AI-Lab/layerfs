//! Native Windows calls accept a private envelope only through the existing
//! secret path. Local refusal cases never need a Store, NFS, or a daemon.
#![cfg(windows)]
use layerfs_api::{call, find, guide, json};
use layerfs_protocol::sdk::SdkValue;
use std::path::PathBuf;

#[path = "../../../../../engine/crates/layerfs-nfs/tests/support/client.rs"]
#[allow(dead_code)]
mod client;
mod controller;
#[path = "../../../../../engine/crates/layerfs-daemon/tests/windows_nfs/fixture.rs"]
#[allow(dead_code)]
mod fixture;
mod live;
mod local;
#[path = "../../../../../control/crates/layerfs-sandbox/tests/support/windows_alias.rs"]
mod windows_alias;
#[path = "../support/windows_table.rs"]
mod windows_table;

fn directory() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let folder = std::env::temp_dir().join(format!(
        "win-nfs-{}-api-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&folder).unwrap();
    folder
}

#[test]
fn windows_commands_have_only_supported_controls() {
    for name in [
        "workspace.exec",
        "workspace.list",
        "sandbox.create",
        "home.clear_log",
    ] {
        assert!(find(name).is_none());
    }
    for cmd in ["mount", "rename", "commit", "unmount", "status"] {
        let name = format!("workspace.{cmd}");
        let call = find(&name).unwrap();
        let arg = call
            .options
            .iter()
            .find(|arg| arg.name == "controller")
            .unwrap();
        assert!(arg.required && arg.redacted());
        assert_eq!(arg.shell, Some("--controller-stdin"));
        assert!(guide::example(&name)
            .unwrap()
            .contains("--controller-stdin"));
        for option in call.args.iter().chain(call.options) {
            assert!(
                guide::arg(&name, option.name).is_some(),
                "{name} {}",
                option.name
            );
            assert!(!matches!(
                option.name,
                "sandbox" | "discard" | "force" | "writeback" | "allow_other" | "path"
            ));
        }
    }
}

#[test]
fn refuse_malformed_foreign_or_stale_inputs_before_connecting() {
    let root = directory();
    let data = controller::example();
    let call_status = |source: &str, ws: &str| {
        let args = SdkValue::map([
            ("caller", SdkValue::text("windows-test")),
            ("controller", SdkValue::text(source)),
            ("workspace", SdkValue::text(ws)),
        ]);
        let err = call(Some(&root), "workspace.status", args, &mut |_| {}).unwrap_err();
        assert_eq!(err.code, "InvalidInput");
        assert!(!err.message.contains("private-marker"));
    };
    let id = format!("host:{}", "09".repeat(32));
    call_status(&json::print(&data), &id);
    let mut bound = layerfs_home::disk::with_field(data, "namespace", SdkValue::Int(1));
    let encoded = json::print(&bound);
    call_status(&encoded, "host:wrong");
    call_status(&encoded, r"\\127.0.1.1\private-marker");
    call_status(&encoded, r"host:\\127.0.1.1\private-marker");
    call_status(&encoded, &id.replace("host:", "sandbox:"));
    call_status(&encoded, &id.replace("09", "0a"));
    call_status(&encoded.replace("\"port\":1", "\"port\":0"), &id);
    call_status(&encoded.replace("\"namespace\":1", "\"namespace\":-1"), &id);
    call_status(&encoded.replace("\"port\":1", "\"port\":1,\"port\":1"), &id);
    call_status(
        &encoded.replace("\"port\":1", "\"port\":1,\"mount\":\"0\""),
        &id,
    );
    if let SdkValue::Map(fields) = &mut bound {
        fields.push(("address".into(), SdkValue::text("private-marker")));
    }
    call_status(&json::print(&bound), &id);
    let trace = std::fs::read_to_string(root.join("home/trace/calls.jsonl")).unwrap();
    assert!(trace.contains("--controller-stdin") && trace.contains(" bytes>"));
    assert!(!trace.contains("private-marker") && !trace.contains(&"03".repeat(32)));
}

#[test]
fn require_an_explicit_host_and_the_controller_store() {
    let root = directory();
    for (name, host, branch) in [
        ("store/windows", false, "work"),
        ("another/windows", true, "work"),
        ("store/windows", true, "main"),
    ] {
        let args = SdkValue::map([
            ("project", SdkValue::text(name)),
            ("branch", SdkValue::text(branch)),
            ("caller", SdkValue::text("windows-test")),
            ("host", SdkValue::Bool(host)),
            (
                "controller",
                SdkValue::text(json::print(&controller::example())),
            ),
        ]);
        let refused = call(Some(&root), "workspace.mount", args, &mut |_| {}).unwrap_err();
        assert_eq!(refused.code, "InvalidInput");
    }
}

#[test]
fn private_mount_answer_requires_detail() {
    let call = find("workspace.mount").unwrap();
    let form = call.form.unwrap();
    let private = r"\\127.0.1.1\private-marker";
    let full = SdkValue::map([
        ("outcome", SdkValue::text("offered")),
        ("path", SdkValue::text(private)),
        ("port", SdkValue::Int(2049)),
        (
            "workspace",
            SdkValue::text(format!("host:{}", "17".repeat(32))),
        ),
        ("namespace", SdkValue::Int(17)),
        ("mount", SdkValue::text("1")),
        ("read_only", SdkValue::Bool(false)),
    ]);
    let answer = |detail| {
        layerfs_api::shape::shape(
            "workspace.mount",
            form,
            call.with,
            full.clone(),
            &layerfs_api::Asked {
                detail,
                ..Default::default()
            },
        )
    };
    let brief = answer(false);
    assert_eq!(brief.get_text("outcome"), Some("offered"));
    assert_eq!(brief.get("read_only"), Some(&SdkValue::Bool(false)));
    assert_eq!(brief.get_int("namespace"), Some(17));
    assert_eq!(brief.get_text("mount"), Some("1"));
    assert!(brief.get("path").is_none() && brief.get("port").is_none());
    assert!(!json::print(&brief).contains("private-marker"));
    let detail = answer(true);
    assert_eq!(detail.get_text("path"), Some(private));
    assert_eq!(detail.get_int("port"), Some(2049));
}
