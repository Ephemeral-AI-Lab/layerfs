//! A Sandbox daemon's answer this build cannot read (a daemon of another
//! LayerFS build) is a public refusal with a fix, never the raw failure's
//! debug text (RF re-check N-A): `Failed` for a read, `Unknown` for an
//! operation whose effect is then not known.
use layerfs_history::WorkspaceId;
use layerfs_protocol::daemon::{Call, CommitControl, Request, WorkspaceToken};
use layerfs_protocol::provision::install::ControlError;
use layerfs_sandbox::internal::{ControlCause, ControlFailure, ControlPhase};
use layerfs_sandbox::route::daemon::refusal::refusal;
use layerfs_sandbox::{OperationCause, OperationFailure};

fn unreadable(request: Request) -> OperationFailure {
    OperationFailure {
        request: request.clone(),
        cause: OperationCause::Exchange(Box::new(ControlFailure {
            call: Call { id: 2, request },
            phase: ControlPhase::Receive,
            attempted: true,
            received: None,
            cause: ControlCause::Protocol(ControlError("control refusal code")),
            fence_error: None,
        })),
    }
}

fn token() -> WorkspaceToken {
    WorkspaceToken {
        workspace: WorkspaceId::from_authority([3; 32]).unwrap(),
        namespace: 1,
    }
}

#[test]
fn an_unreadable_status_is_failed_with_the_doctor_as_fix() {
    let refused = refusal(&unreadable(Request::Status(token()))).unwrap();
    assert_eq!(refused.code, "Failed");
    assert!(refused.message.contains("another build"), "{refused:?}");
    assert!(!refused.message.contains("OperationFailure"), "{refused:?}");
    assert_eq!(refused.detail.get_text("fix"), Some("layerfs home doctor"));
}

#[test]
fn an_unreadable_commit_answer_leaves_its_outcome_unknown() {
    let commit = Request::Commit(
        CommitControl {
            caller: None,
            token: token(),
            force: false,
            message: None,
            expected: None,
        },
        None,
    );
    let refused = refusal(&unreadable(commit)).unwrap();
    assert_eq!(refused.code, "Unknown");
    assert_eq!(refused.detail.get_text("outcome"), Some("unknown"));
    assert_eq!(refused.detail.get_text("fix"), Some("layerfs home doctor"));
}

/// The daemon's SDK refusal passes through as it came only for the two
/// requests it may refuse so (a writeback attach, a drain); for any other
/// request it is not a refusal this mapping names.
#[test]
fn an_sdk_refusal_passes_through_only_for_attach_with_and_drain() {
    use layerfs_protocol::daemon::Reply;
    use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
    let unsupported = SdkRefusal {
        code: "Unsupported".to_owned(),
        message: "not served".to_owned(),
        detail: SdkValue::map([("phase", SdkValue::text("attach:writeback"))]),
    };
    let answered = |request: Request| OperationFailure {
        request,
        cause: OperationCause::Unexpected(Reply::SdkRefused(unsupported.clone())),
    };
    let mount_wb = Request::Mount {
        workspace: token().workspace,
        target: layerfs_protocol::daemon::BindTarget::Id(
            layerfs_history::BranchId::from_authority([4; 16]),
        ),
        place: layerfs_protocol::daemon::MountPlace::default(),
        options: layerfs_protocol::daemon::MountOptions {
            writeback: true,
            ..Default::default()
        },
    };
    let mount_plain = Request::Mount {
        workspace: token().workspace,
        target: layerfs_protocol::daemon::BindTarget::Id(
            layerfs_history::BranchId::from_authority([4; 16]),
        ),
        place: layerfs_protocol::daemon::MountPlace::default(),
        options: layerfs_protocol::daemon::MountOptions::default(),
    };
    assert_eq!(refusal(&answered(mount_wb)), Some(unsupported.clone()));
    assert_eq!(
        refusal(&answered(Request::Drain(token()))),
        Some(unsupported.clone())
    );
    assert_eq!(refusal(&answered(Request::Status(token()))), None);
    assert_eq!(refusal(&answered(mount_plain)), None);
}
