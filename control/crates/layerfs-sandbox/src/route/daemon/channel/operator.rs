//! Daemon backend method admission (#428).
use crate::{internal::Control, SdkError, SdkResult};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

/// Calls one daemon backend method: `sandbox.list_workspaces`,
/// `backend.daemon.connection_failures`, or one Workspace's modified paths.
/// Any other method is refused before it is sent.
/// The daemon's bounded changed-path read of one Workspace.
pub const CHANGED: &str = "backend.daemon.workspace.list_changed";

/// What the daemon holds: its Workspace registry alone, no Store, history or
/// overlay read (the doctor's page; its `total` counts every entry).
pub const HELD: &str = "sandbox.doctor_workspaces";

pub fn call(control: &mut Control, method: &str, args: SdkValue) -> SdkResult {
    match method {
        layerfs_protocol::daemon::OPERATION => {
            crate::route::daemon::call::exchange_call(control, method, args)
        }
        "sandbox.list_workspaces" | HELD => {
            crate::route::daemon::call::exchange_call(control, method, args)
        }
        // a Workspace's changes from one bounded overlay read (call surface
        // 2.0 `workspace.status`, and a Dirty unmount's paths)
        CHANGED => crate::route::daemon::call::exchange_call(control, method, args),
        _ => Err(SdkError::Refused(SdkRefusal {
            code: "UnknownMethod".into(),
            message: format!("no daemon backend method {method}"),
            detail: SdkValue::Null,
        })),
    }
}
