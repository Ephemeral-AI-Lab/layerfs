//! A writeback Attach this daemon cannot serve (no FUSE kernel serving here,
//! the NFS route, or a kernel without the capability) is refused
//! `Unsupported` and releases the bind before it: the caller sends no
//! unmount after the refusal, so no binding and no overlay file stay behind.
//! An `allow_other` Attach off the `fuse-user` route (#1207) is refused the
//! same way, under its own phase.
use crate::fixture;
use layerfs_daemon::workspace::Failure;
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_protocol::{
    daemon::{ControlCode, Reply, Request},
    sdk::SdkValue,
};

#[test]
fn a_refused_writeback_attach_releases_its_binding_and_overlay_file() {
    let f = fixture::Fixture::new("writeback-refusal");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let token = match f
        .service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([121; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    {
        Reply::Bound { token, .. } => token,
        other => panic!("{other:?}"),
    };
    let file = f.host.directory.join(format!("{}.sqlite", token.namespace));
    assert!(file.is_file(), "the bind made the Workspace's overlay file");
    let refused = f
        .service
        .execute_control(&Request::AttachWith {
            io_uring: false,
            token,
            writeback: true,
            name: None,
            target: None,
            allow_other: false,
        })
        .unwrap();
    match &refused.reply {
        Reply::SdkRefused(refusal) => {
            assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
            assert_eq!(
                refusal.detail.get("phase"),
                Some(&SdkValue::text("attach:writeback"))
            );
            assert_eq!(refusal.detail.get("released"), Some(&SdkValue::Bool(true)));
        }
        other => panic!("{other:?}"),
    }
    drop(refused);
    match f.service.execute_control(&Request::Status(token)) {
        Err(Failure::Rejected(ControlCode::Missing, _)) => {}
        other => panic!("the Workspace is still bound: {other:?}"),
    }
    assert!(!file.exists(), "the overlay file is deleted");
    // A Drain of the released Workspace is refused like any other request.
    assert!(f.service.execute_control(&Request::Drain(token)).is_err());
    f.cleanup();
}

#[test]
fn an_io_uring_attach_without_fuse_serving_releases_its_binding() {
    let f = fixture::Fixture::new("io-uring-refusal");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let token = match f
        .service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([123; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    {
        Reply::Bound { token, .. } => token,
        other => panic!("{other:?}"),
    };
    let file = f.host.directory.join(format!("{}.sqlite", token.namespace));
    assert!(file.is_file(), "the bind made the Workspace's overlay file");
    let refused = f
        .service
        .execute_control(&Request::AttachWith {
            io_uring: true,
            token,
            writeback: false,
            name: None,
            target: None,
            allow_other: false,
        })
        .unwrap();
    match &refused.reply {
        Reply::SdkRefused(refusal) => {
            assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
            assert_eq!(
                refusal.detail.get("phase"),
                Some(&SdkValue::text("attach:io-uring"))
            );
            assert_eq!(refusal.detail.get("released"), Some(&SdkValue::Bool(true)));
        }
        other => panic!("{other:?}"),
    }
    drop(refused);
    match f.service.execute_control(&Request::Status(token)) {
        Err(Failure::Rejected(ControlCode::Missing, _)) => {}
        other => panic!("the Workspace is still bound: {other:?}"),
    }
    assert!(!file.exists(), "the overlay file is deleted");
    f.cleanup();
}

#[test]
fn an_allow_other_attach_off_the_fuse_user_route_releases_its_binding() {
    let f = fixture::Fixture::new("allow-other-refusal");
    let branch = BranchId::from_bytes(f.host.project.manifest.branch).unwrap();
    let token = match f
        .service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([122; 32]).unwrap(),
            branch,
        })
        .unwrap()
        .reply
    {
        Reply::Bound { token, .. } => token,
        other => panic!("{other:?}"),
    };
    let file = f.host.directory.join(format!("{}.sqlite", token.namespace));
    assert!(file.is_file(), "the bind made the Workspace's overlay file");
    let refused = f
        .service
        .execute_control(&Request::AttachWith {
            io_uring: false,
            token,
            writeback: false,
            name: None,
            target: None,
            allow_other: true,
        })
        .unwrap();
    match &refused.reply {
        Reply::SdkRefused(refusal) => {
            assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
            assert_eq!(
                refusal.detail.get("phase"),
                Some(&SdkValue::text("attach:allow-other"))
            );
            assert!(refusal.message.contains("fuse-user"), "{refusal:?}");
            assert_eq!(refusal.detail.get("released"), Some(&SdkValue::Bool(true)));
        }
        other => panic!("{other:?}"),
    }
    drop(refused);
    match f.service.execute_control(&Request::Status(token)) {
        Err(Failure::Rejected(ControlCode::Missing, _)) => {}
        other => panic!("the Workspace is still bound: {other:?}"),
    }
    assert!(!file.exists(), "the overlay file is deleted");
    f.cleanup();
}
