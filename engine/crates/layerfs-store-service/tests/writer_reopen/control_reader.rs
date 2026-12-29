//! A server restart cannot turn an unknown mount back into a writer.
use crate::adversary::{commit, write};
use crate::testerwr::*;
use layerfs_store_service::store::CommitError;

#[test]
fn a_lost_commit_stays_terminal_after_the_server_restarts() {
    let Some(rig) = rig("wr_restart_resolve") else {
        return;
    };
    let branch = rig.store.fork("work");
    let workspace = rig.service.bind(branch);
    write(&workspace, "/warm", b"warm\n");
    committed(&workspace, "warm-up");
    let (old, _) = lose_commit(&rig, &workspace, branch, "/lost");
    assert!(workspace.broken().is_some());
    for pid in live_proxied(&rig) {
        kill(&rig.store, pid);
    }
    rig.proxy.arm(None);
    for _ in 0..2 {
        assert!(matches!(
            commit(&workspace).unwrap_err().error,
            CommitError::InFlight
        ));
    }
    assert_eq!(rig.proxy.disarm().seen, 0, "no Store traffic");
    let chain = rig.store.chain(branch);
    assert_eq!(chain[0].parent, Some(old));
    assert!(workspace.broken().is_some());
    let _ = rig.service.try_unmount(workspace);
    rig.service.abandon();
}
