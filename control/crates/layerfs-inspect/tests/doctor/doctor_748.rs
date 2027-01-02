//! Ephemeral-AI-Lab/layerfs#748 (layerfs-project#227 §8.1): after a forced
//! `machine stop` ended a Sandbox's runtime, `sandbox remove` answers
//! `already_gone` and leaves the Store's mount admission of its Workspace;
//! the Store probe, which said `ok` before, now gives `store.mount_holders`
//! with the proven remedy. Holders of another home on the same Store are a
//! notice, and a healthy Workspace's holder is never reported.
//!
//! The reproduction drives the product's own `store create`, project add
//! and `sandbox remove` (the Sandbox's side dispatched in this process), and
//! registers the holder as a daemon's mount registers it (Workspace,
//! Sandbox, machine, the Sandbox's generation). The Store is a sqlite Store
//! on `native`, so no worker runs; it needs a filesystem that carries a
//! Store (the privileged Linux container's ext4 `/tmp`; elsewhere it prints
//! `NOT_RUN`).
use crate::store_holders;
use layerfs_home::disk::paths;
use layerfs_inspect::doctor::verdict::{Status, Verdict};
use layerfs_inspect::node::kind::Kind;
use store_holders::{
    hold, holders, machine, native_store, op_hex, probe, remove_sandbox, sandbox, Home,
};

#[test]
fn a_removed_sandbox_s_holder_gives_store_mount_holders_and_others_are_a_notice() {
    let home = Home::new("748");
    if !native_store(&home.root, "s") {
        return;
    }
    let ours = home.generation(100);
    let healthy = home.generation(200);
    // Sandbox sb on machine dev mounts main; dk on docker is a healthy
    // Workspace's Sandbox
    machine(&home.root, "dev", "running");
    sandbox(&home.root, "sb", "dev", &ours, false);
    sandbox(&home.root, "dk", "docker", &healthy, false);
    hold(&home.root, "s", 0x74, ("sb", "dev"), &ours);
    hold(&home.root, "s", 0x75, ("dk", "docker"), &healthy);
    assert_eq!(probe(&home.root, Kind::Store, "s"), Verdict::ok());

    // `machine stop dev` stopped its VM and closed sb by its records: its
    // records go, its mount admission stays
    machine(&home.root, "dev", "stopped");
    sandbox(&home.root, "sb", "dev", &ours, true);
    remove_sandbox(&home.root, "sb");
    assert!(!paths::sandbox_dir(&home.root, "sb").exists());
    assert!(paths::sandbox_tombstone(&home.root, "dev", "sb").exists());

    let verdict = probe(&home.root, Kind::Store, "s");
    assert_eq!(verdict.status, Status::Error, "{verdict:?}");
    assert_eq!(verdict.check, Some("store.mount_holders"));
    let rows = holders(&verdict);
    assert_eq!(rows.len(), 1, "only sb's holder: {verdict:?}");
    assert_eq!(rows[0].get_text("operation"), Some(op_hex(0x74).as_str()));
    assert_eq!(rows[0].get_text("liveness"), Some("dead"));
    assert!(
        verdict
            .message
            .as_deref()
            .is_some_and(|m| m.contains("Sandbox sb")),
        "{verdict:?}"
    );
    let remedy = verdict.remedy.expect("the proven remedy");
    assert_eq!(remedy.steps.len(), 1);
    let args = &remedy.steps[0].args;
    assert_eq!(args.get_text("op"), Some(op_hex(0x74).as_str()));
    assert_eq!(args.get_text("action"), Some("drop"));
    assert!(args.get_bool("expect_dead"));
    assert!(!args.get_bool("force"));

    // another home's holder on the same Store is a notice once sb's is
    // dropped; dk's healthy holder is never named
    hold(
        &home.root,
        "s",
        0x76,
        ("theirs", "box"),
        "p1:ffff.sandbox:1:aa",
    );
    for step in &remedy.steps {
        store_holders::run_step(&home.root, step);
    }
    let verdict = probe(&home.root, Kind::Store, "s");
    assert_eq!(verdict.status, Status::Notice, "{verdict:?}");
    assert_eq!(verdict.check, Some("store.mount_holders"));
    let rows = holders(&verdict);
    assert_eq!(rows.len(), 1, "{verdict:?}");
    assert_eq!(rows[0].get_text("sandbox"), Some("theirs"));
    assert!(verdict.remedy.is_none());
}
