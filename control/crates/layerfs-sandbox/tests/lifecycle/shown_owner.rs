//! The owner a container Sandbox's mounts show is the one Project Init writes
//! into the git indexes it imports. Another one costs the first `git status`
//! of every Workspace a read of the whole work tree, and git still answers
//! right, so nothing else would tell.
use layerfs_project::CommandUser;
use layerfs_protocol::provision::daemon_setup::KernelRoute;
use layerfs_protocol::provision::manifest::{ProviderKind, StoreManifest, StoreProfile};
use layerfs_protocol::DaemonStore;
use layerfs_sandbox::lifecycle::serve::setup;

#[test]
fn init_writes_the_owner_a_container_s_mounts_show() {
    let locator = "/layerfs/store/s.sqlite".to_owned();
    let manifest = StoreManifest {
        provider: ProviderKind::Sqlite,
        locator: locator.clone(),
        profile: StoreProfile::Normal,
        binding: vec![7; 32],
        cursor_key: [9; 32],
        stack: [0; 17],
        branch: [0; 17],
        root: [0; 32],
        bytes: 1,
        host_sqlite: "3.50.4".into(),
        daemon_sqlite: Some("3.50.4".into()),
    };
    let store = DaemonStore::Sqlite {
        locator,
        install: Some(manifest),
    };
    let daemon = setup([1; 32], [2; 32], store, KernelRoute::Fuse);
    let CommandUser { uid, gid } = CommandUser::default();
    assert_eq!((daemon.command_uid, daemon.command_gid), (uid, gid));
}
