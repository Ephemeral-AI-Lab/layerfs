//! Remedy proofs (layerfs-project#227 §2.4, §8.1, D6): each remedy in
//! `doctor::remedy::PROOFS` is proven here by its named test, which reaches
//! the finding, runs the remedy's steps as an SDK calls them, and sees the
//! node `ok`. A remedy without its proof is never emitted
//! (`Remedy::proven`). Needs a filesystem that carries a sqlite Store (the
//! privileged Linux container's ext4 `/tmp`; elsewhere it prints
//! `NOT_RUN`).
#![cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../support/store_holders.rs"]
mod store_holders;
use layerfs_inspect::doctor::probe::store::mount_holders::REMEDY;
use layerfs_inspect::doctor::verdict::{Status, Verdict};
use layerfs_inspect::node::kind::Kind;
use store_holders::{hold, machine, native_store, probe, remove_sandbox, run_step, sandbox, Home};

/// `store.mount_holders.settle_release` (Ephemeral-AI-Lab/layerfs#748): a
/// Sandbox removed after a forced `machine stop` left its mount admission;
/// `store repair-mount-holders <store>/<project> <branch> settle --op <op>`
/// then `release` end it, and the Store's holders are `ok`.
#[test]
fn store_mount_holders_settle_release() {
    let home = Home::new("proof-748");
    if !native_store(&home.root, "s") {
        return;
    }
    let generation = home.generation(300);
    machine(&home.root, "dev", "stopped");
    sandbox(&home.root, "sb", "dev", &generation, true);
    hold(&home.root, "s", 0x77, ("sb", "dev"), &generation);
    remove_sandbox(&home.root, "sb");

    let found = probe(&home.root, Kind::Store, "s");
    assert_eq!(found.status, Status::Error, "{found:?}");
    assert_eq!(found.check, Some("store.mount_holders"));
    let remedy = found.remedy.expect("the remedy");
    assert_eq!(remedy.id, REMEDY);
    let answers: Vec<_> = remedy
        .steps
        .iter()
        .map(|step| run_step(&home.root, step))
        .collect();
    assert_eq!(
        answers[0].get_text("status"),
        Some("uncertain"),
        "{answers:?}"
    );
    assert_eq!(answers[1].get_text("status"), Some("done"), "{answers:?}");

    assert_eq!(probe(&home.root, Kind::Store, "s"), Verdict::ok());
}
