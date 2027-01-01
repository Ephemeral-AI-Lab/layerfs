//! Acceptance check for `WorkspaceStatus.broken` on `Request::Status`:
//! a broken Workspace reports its first cause in `broken`, while a healthy peer
//! on the same daemon reports `broken: None`.
#[allow(dead_code)]
#[path = "support/install/control_fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "support/install/host.rs"]
mod support;

use layerfs_daemon::ServiceClass;
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_overlay::OverlayError;
use layerfs_protocol::daemon::{Reply, Request, WorkspaceToken};

fn bound_token(reply: &Reply) -> WorkspaceToken {
    match reply {
        Reply::Mounted { token, .. } => *token,
        other => panic!("expected Reply::Mounted, got {other:?}"),
    }
}

#[test]
fn status_reports_broken_cause_only_for_the_broken_workspace() {
    let f = fixture::Fixture::new("status-broken-field");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();

    let broken_ws = bound_token(
        &f.service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([0x51; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply,
    );
    let peer_ws = bound_token(
        &f.service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([0x52; 32]).unwrap(),
                target: layerfs_protocol::daemon::BindTarget::Id(branch),
                place: layerfs_protocol::daemon::MountPlace::default(),
                options: layerfs_protocol::daemon::MountOptions::default(),
            })
            .unwrap()
            .reply,
    );

    let op = f.service.operation(broken_ws).unwrap();
    let route = op.workspace().route();
    let _ = op
        .overlay()
        .call(
            route,
            ServiceClass::General,
            None,
            |_| -> Result<(), OverlayError> { panic!("first-status-panic") },
        )
        .expect_err("panicking job fails");
    drop(op);

    let Reply::Status(broken_status) = f
        .service
        .execute_control(&Request::Status(broken_ws))
        .unwrap()
        .reply
    else {
        panic!("expected Reply::Status");
    };
    let cause = broken_status
        .broken
        .as_deref()
        .expect("broken WorkspaceStatus must carry cause");
    assert!(
        cause.contains("first-status-panic"),
        "unexpected broken cause: {cause:?}"
    );

    let Reply::Status(peer_status) = f
        .service
        .execute_control(&Request::Status(peer_ws))
        .unwrap()
        .reply
    else {
        panic!("expected Reply::Status");
    };
    assert_eq!(peer_status.broken, None);

    f.service.unmount(broken_ws).unwrap();
    f.service.unmount(peer_ws).unwrap();
    f.cleanup();
}
