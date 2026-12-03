//! Ephemeral-AI-Lab/layerfs#749 (layerfs-project#227 §8.1): a project whose
//! record lost its manifest, as a worker Init before
//! Ephemeral-AI-Lab/layerfs#751 left it on the home and a `store move` back
//! to `native` kept it, gives `project.manifest` with `no_fix_reason` (no
//! call restores a manifest), where the doctor said `ok` before. The
//! project is made by the product's own `store create` and project add on
//! `native`, so no worker runs; it needs a filesystem that carries a sqlite
//! Store (the privileged Linux container's ext4 `/tmp`; elsewhere it prints
//! `NOT_RUN`).
#![cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../support/store_holders.rs"]
mod store_holders;
use layerfs_home::disk::{paths, read_record, write_entity};
use layerfs_inspect::doctor::probe::project::NO_MANIFEST_FIX;
use layerfs_inspect::doctor::verdict::{Status, Verdict};
use layerfs_inspect::node::kind::Kind;
use layerfs_protocol::sdk::SdkValue;
use store_holders::{native_store, probe, Home};

#[test]
fn a_record_without_its_manifest_gives_project_manifest_with_no_fix() {
    let home = Home::new("749");
    if !native_store(&home.root, "s") {
        return;
    }
    assert_eq!(probe(&home.root, Kind::Project, "s/app"), Verdict::ok());

    // the home's record as the worker Init wrote it: { v, name, stack,
    // created }, its `manifest` and `installed` only on the worker
    let path = paths::project_record(&home.root, "s", "app");
    let Some(SdkValue::Map(fields)) = read_record(&path).unwrap() else {
        panic!("project app's record")
    };
    let kept: Vec<_> = (fields.into_iter())
        .filter(|(name, _)| name != "manifest" && name != "installed")
        .collect();
    write_entity(&path, &SdkValue::Map(kept)).unwrap();

    let verdict = probe(&home.root, Kind::Project, "s/app");
    assert_eq!(verdict.status, Status::Error, "{verdict:?}");
    assert_eq!(verdict.check, Some("project.manifest"));
    assert!(verdict.remedy.is_none(), "{verdict:?}");
    assert_eq!(verdict.no_fix_reason.as_deref(), Some(NO_MANIFEST_FIX));
    assert!(
        verdict
            .message
            .as_deref()
            .is_some_and(|m| m.contains("manifest")),
        "{verdict:?}"
    );
    // the Store's own node is not blocked by it
    assert_eq!(probe(&home.root, Kind::Store, "s"), Verdict::ok());
}
