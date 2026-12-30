//! The handoff keeps named Branches and the retiring daemon's exact leases.
use layerfs_home::disk::read_record;
use layerfs_protocol::sdk::{hex, SdkValue};
use layerfs_sandbox::{
    lifecycle::mount_intents::{handed_destroyed, Bound, Branch},
    record::{discovery, unmount_guard::retired_by, WorkspaceRecord},
};

#[test]
fn a_hex_named_branch_round_trips_as_named() {
    // 32 lowercase hex characters are a valid branch name: the decoding
    // must keep it Named, not mistake it for a Branch id and discard
    // against the wrong identity.
    let name = "0123456789abcdef0123456789abcdef";
    let id = [7u8; 32];
    let ending = vec![(
        "s".to_owned(),
        vec![Bound {
            path: "/w".to_owned(),
            bound: Some((id, Branch::Named("p".to_owned(), name.to_owned()))),
        }],
    )];
    let encoded = handed_destroyed(&ending).unwrap();
    let SdkValue::List(items) = encoded else {
        panic!("not a list")
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].get_text("store"), Some("s"));
    let decoded = Bound::from_handoff(&items[0]);
    assert_eq!(decoded.path, "/w");
    match decoded.bound {
        Some((got, Branch::Named(project, branch))) => {
            assert_eq!(got, id);
            assert_eq!(project, "p");
            assert_eq!(branch, name);
        }
        _ => panic!("a hex-named branch did not decode as Named"),
    }
}

#[test]
fn retirement_selection_requires_completed_cleanup_and_exact_owner() {
    use layerfs_home::{disk::private_dir, secret::keys};
    let root = std::env::temp_dir().join(format!(
        "layerfs-retirement-{}",
        hex(&layerfs_home::record::token::random().unwrap()[..8])
    ));
    let workspace = root.join("workspace");
    let daemon = discovery::daemon_dir(&root, "shop");
    for directory in [
        root.as_path(),
        workspace.as_path(),
        daemon.parent().unwrap(),
        daemon.as_path(),
    ] {
        private_dir(directory).unwrap();
    }
    let instance = [1; 32];
    let write = |n: u8, owner: [u8; 32], pending: bool| {
        let id = hex(&[n; 32]);
        let path = workspace.join(format!("{id}.unmount"));
        let json = path.with_extension("json");
        WorkspaceRecord::mounted(id, None, ("app", "shop"), ("b1", "/shared"), 8)
            .write(&json)
            .unwrap();
        let binding = read_record(&json).unwrap().unwrap();
        layerfs_store::data::project::record::discovery::save(
            &path,
            SdkValue::map([
                ("v", SdkValue::Int(1)),
                ("state", SdkValue::text("Unmounted")),
                ("path", SdkValue::text("/shared")),
                ("binding", binding),
                ("instance", SdkValue::text(hex(&owner))),
                ("controlCleanup", SdkValue::Bool(pending)),
                (
                    "answer",
                    SdkValue::map([("cleanup", SdkValue::text("Held"))]),
                ),
            ]),
        )
        .unwrap();
        std::fs::remove_file(json).unwrap();
        path
    };
    let own = write(3, instance, false);
    let pending = write(4, instance, true);
    let other = write(5, [2; 32], false);
    assert!(retired_by(&root, "shop").unwrap().is_empty());
    keys::save_daemon_keys(
        &daemon,
        &SdkValue::map([("instance", SdkValue::Bytes(instance.to_vec()))]),
    )
    .unwrap();
    let mut selected = retired_by(&root, "shop").unwrap();
    assert_eq!(selected.len(), 1);
    let selected = selected.pop().unwrap();
    assert_eq!(selected.intent().bound.as_ref().unwrap().0, [3; 32]);
    assert!(own.exists(), "selection alone is not proof of daemon death");
    selected.collect().unwrap();
    assert!(!own.exists() && pending.exists() && other.exists());
    std::fs::remove_dir_all(root).unwrap();
}
