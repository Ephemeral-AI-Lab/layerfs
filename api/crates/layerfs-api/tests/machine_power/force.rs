//! `machine stop --force`, for a worker that does not answer: a
//! provider-direct stop that never contacts the worker, preserves storage,
//! and closes the Sandboxes on the machine by their records without asking
//! anything (one root, one build, 2026-12-09: `closed`). A plain stop of
//! that machine is not refused for its Sandboxes; its provider stop runs.
#![cfg(feature = "machine")]
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_protocol::sdk::SdkValue;
use std::{net::TcpListener, os::unix::fs::PermissionsExt, path::Path};
fn t(value: &str) -> SdkValue {
    SdkValue::text(value)
}
fn call(
    home: &Path,
    name: &str,
    args: &[(&str, SdkValue)],
) -> Result<SdkValue, layerfs_protocol::sdk::SdkRefusal> {
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        SdkValue::Map(
            (args.iter())
                .map(|(name, value)| ((*name).to_owned(), value.clone()))
                .chain([("detail".to_owned(), SdkValue::Bool(true))])
                .collect(),
        ),
        &mut |_| {},
    )
}
#[test]
fn force_stop_bypasses_in_use_and_dead_worker_preserving_disk_store_and_records() {
    let name =
        "force::force_stop_bypasses_in_use_and_dead_worker_preserving_disk_store_and_records";
    if !crate::shortened::shortened(name, &[("LAYERFS_TEST_WORKER_HELLO_MS", 1_000)]) {
        return;
    }
    let _env = crate::env_lock();
    let root = std::env::temp_dir().join(format!("lfs-force-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    home::open(&home).unwrap();
    let tool = root.join("limactl");
    std::fs::write(
        &tool,
        r#"#!/bin/sh
d=${0%/*}
echo "$*" >> "$d/calls"
case "$1" in
 list) printf 'Running\t/nonexistent\n';;
 stop) test "$2" = --force || exit 19; test ! -f "$d/refuse" || exit 18;;
 *) exit 17;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("PATH", &root);
    // only the stand-ins: no fallback folder after PATH
    std::env::set_var("LAYERFS_TOOL_FALLBACKS", "");
    write_record(
        &paths::machine_record(&home, "vm"),
        &SdkValue::map([
            ("name", t("vm")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-vm")),
            ("state", t("running")),
        ]),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let worker = SdkValue::map([
        ("address", t(&listener.local_addr().unwrap().to_string())),
        ("secret", t("aa")),
    ]);
    write_record(&paths::worker_record(&home, "vm"), &worker).unwrap();
    for (sandbox, machine) in [("one", "vm"), ("two", "vm")] {
        write_record(
            &paths::sandbox_record(&home, sandbox),
            &SdkValue::map([
                ("name", t(sandbox)),
                ("id", t(sandbox)),
                ("machine", t(machine)),
                ("project", t("shop/app")),
            ]),
        )
        .unwrap();
        write_record(
            &paths::workspace_dir(&home, sandbox).join("work.json"),
            &SdkValue::map([("name", t("work")), ("path", t("/workspaces/one"))]),
        )
        .unwrap();
    }
    let (store, disk) = (paths::store_file(&home, "shop"), root.join("disk.img"));
    write_record(
        &paths::store_record(&home, "shop"),
        &SdkValue::map([
            ("name", t("shop")),
            ("kind", t("sqlite")),
            ("machine", t("vm")),
            ("profile", t("normal")),
        ]),
    )
    .unwrap();
    let store_record = std::fs::read(paths::store_record(&home, "shop")).unwrap();
    std::fs::write(&store, b"saved-store").unwrap();
    std::fs::write(&disk, b"saved-disk").unwrap();
    // a plain stop is not refused for the Sandboxes: the silent worker
    // closes none, and the stand-in provider refuses a stop without
    // `--force`, so the stop fails and every record stays
    let plain = call(&home, "machine.stop", &[("machine", t("vm"))]).unwrap_err();
    assert_ne!(plain.code, "InUse", "{plain:?}");
    assert!(paths::sandbox_record(&home, "one").is_file());
    // its one hello to the silent worker, which nothing answered
    let _ = listener.accept();
    let stopped = call(
        &home,
        "machine.stop",
        &[("machine", t("vm")), ("force", SdkValue::Bool(true))],
    )
    .unwrap();
    assert_eq!(stopped.get_text("outcome"), Some("stopped"));
    assert!(stopped.get_bool("forced"));
    assert!(stopped.get("stopped_sandboxes").is_none(), "{stopped:?}");
    assert_eq!(
        stopped.get("closed"),
        Some(&SdkValue::List(vec![t("one"), t("two")]))
    );
    assert_eq!(
        stopped.get("unknown_workspaces"),
        Some(&SdkValue::List(vec![t("one:work"), t("two:work")]))
    );
    assert!(
        matches!(listener.accept(),Err(error) if error.kind()==std::io::ErrorKind::WouldBlock),
        "worker must never be contacted"
    );
    assert!(!paths::worker_record(&home, "vm").exists());
    assert!(paths::machine_record(&home, "vm").exists());
    // its Sandboxes were closed: no record of them is left
    let gone = call(&home, "sandbox.get", &[("sandbox", t("one"))]).unwrap_err();
    assert_eq!(
        (gone.code.as_str(), gone.detail.get_text("code")),
        ("NotFound", Some("NoSuchSandbox")),
        "{gone:?}"
    );
    assert!(!paths::sandbox_dir(&home, "one").exists());
    assert!(!paths::sandbox_dir(&home, "two").exists());
    let logs = std::fs::read_to_string(root.join("calls")).unwrap();
    assert_eq!(
        logs.lines()
            .filter(|line| line.starts_with("stop --force"))
            .count(),
        1
    );
    assert!(!logs.contains("start") && !logs.contains("delete"));
    assert_eq!(std::fs::read(&store).unwrap(), b"saved-store");
    assert_eq!(
        std::fs::read(paths::store_record(&home, "shop")).unwrap(),
        store_record
    );
    assert_eq!(std::fs::read(&disk).unwrap(), b"saved-disk");
    assert!(read_record(&paths::machine_record(&home, "vm"))
        .unwrap()
        .unwrap()
        .get("op")
        .is_none());
    let again = call(
        &home,
        "machine.stop",
        &[("machine", t("vm")), ("force", SdkValue::Bool(true))],
    )
    .unwrap();
    assert_eq!(again.get_text("outcome"), Some("stopped"));
    let got = call(&home, "machine.get", &[("machine", t("vm"))]).unwrap();
    assert_eq!(got.get_text("state"), Some("stopped"));
    // A failed later provider operation retains worker/state and explicit unresolved custody.
    write_record(&paths::worker_record(&home, "vm"), &worker).unwrap();
    std::fs::write(root.join("refuse"), b"fail once").unwrap();
    let before = std::fs::read(paths::worker_record(&home, "vm")).unwrap();
    let failed = call(
        &home,
        "machine.stop",
        &[("machine", t("vm")), ("force", SdkValue::Bool(true))],
    )
    .unwrap_err();
    assert_eq!(failed.code, "Failed");
    assert_eq!(
        std::fs::read(paths::worker_record(&home, "vm")).unwrap(),
        before
    );

    let machine = read_record(&paths::machine_record(&home, "vm"))
        .unwrap()
        .unwrap();
    assert!(machine.get("op").unwrap().get_bool("uncertain"));
    // Only a fresh explicit request reconciles the uncertain stop; no internal retry occurred.
    std::fs::remove_file(root.join("refuse")).unwrap();
    let recovered = call(
        &home,
        "machine.stop",
        &[("machine", t("vm")), ("force", SdkValue::Bool(true))],
    )
    .unwrap();
    assert_eq!(recovered.get_text("outcome"), Some("stopped"));
    let native = call(
        &home,
        "machine.stop",
        &[
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("force", SdkValue::Bool(true)),
        ],
    )
    .unwrap();
    assert_eq!(native.get_text("outcome"), Some("stopped"));
    let native = call(
        &home,
        "machine.get",
        &[("machine", t(layerfs_home::names::HOST_MACHINE))],
    )
    .unwrap();
    // a stopped host machine stays stopped until `machine start` (D7)
    assert_eq!(native.get_text("state"), Some("stopped"));
    std::fs::remove_dir_all(root).unwrap();
}
