//! The owner a container Sandbox's mounts show is the one Project Init writes
//! into the git indexes it imports. Another one costs the first `git status`
//! of every Workspace a read of the whole work tree, and git still answers
//! right, so nothing else would tell.
use layerfs_project::CommandUser;
use layerfs_protocol::provision::daemon_setup::KernelRoute;
use layerfs_protocol::DaemonStore;
use layerfs_sandbox::lifecycle::serve::setup;

#[test]
fn init_writes_the_owner_a_container_s_mounts_show() {
    let store = DaemonStore::Sqlite {
        locator: "/layerfs/store/s.sqlite".to_owned(),
        install: None,
    };
    let daemon = setup([1; 32], [2; 32], store, KernelRoute::Fuse);
    let CommandUser { uid, gid } = CommandUser::default();
    assert_eq!((daemon.command_uid, daemon.command_gid), (uid, gid));
}
