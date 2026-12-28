//! Windows direct and discovery stages of a bound Workspace.
use super::WorkspaceApi;
use crate::route::daemon::refusal::failure;
use crate::{OperationCause, OperationFailure};
use layerfs_home::reply::outcome::refused;
use layerfs_os::windows_rename::{self, Source};
use layerfs_protocol::daemon::{
    ControlCode, Reply, Request, WindowsNfsControl, WindowsNfsReply, WindowsNfsStep, WorkspaceToken,
};
use layerfs_protocol::{daemon::WindowsNfsEndpoint, sdk::SdkRefusal};
use std::io;

impl WorkspaceApi<'_> {
    /// Send one Windows attachment operation. Only the authenticated controller
    /// receives an export path. The acknowledgement of a new endpoint does
    /// not constitute operating-system mount readiness.
    ///
    /// An Unc offer has no letter. Keep its private root off command lines,
    /// flush and close every Windows writer, and independently verify delivery
    /// before reporting ClosedUnc. Commit still requires a successful drain.
    /// ObserveUnc samples completed UMNT replies without closing anything.
    /// A later count can help time release after the last file closes.
    /// It cannot identify a client, prove a flush or authorize ClosedUnc.
    /// Close every direct client before Finish. Detached requires a verified
    /// ordinary unmount of this exact mapping and proof the slot is free.
    /// A lost reply cannot authorize replay or an inferred completion.
    pub fn windows_nfs(
        &mut self,
        token: WorkspaceToken,
        step: WindowsNfsStep,
    ) -> Result<WindowsNfsReply, Box<OperationFailure>> {
        let request = Request::WindowsNfs(WindowsNfsControl { token, step });
        match self.exchange(request.clone())? {
            Reply::WindowsNfs(result) => Ok(result),
            other => Err(OperationFailure::unexpected(request, other)),
        }
    }

    /// Rename the open entry to a sibling on this writable UNC export.
    /// The authenticated daemon selects the private endpoint. The caller
    /// cannot redirect the operation to a different share or volume.
    pub fn rename_unc_sibling(
        &mut self,
        token: WorkspaceToken,
        mount: u64,
        path: &str,
        name: &str,
    ) -> Result<(), SdkRefusal> {
        windows_rename::validate(path, name).map_err(access_error)?;
        let reply = self
            .windows_nfs(token, WindowsNfsStep::ForRename(mount))
            .map_err(rename_failure)?;
        let endpoint = reply
            .endpoint
            .ok_or_else(|| refused("InvalidInput", "missing Windows UNC endpoint"))?;
        let host = WindowsNfsEndpoint::unc_host(token);
        let share = endpoint
            .path
            .strip_prefix('/')
            .ok_or_else(|| refused("InvalidInput", "invalid Windows UNC export"))?;
        let source = Source::open(host, share, path, name).map_err(access_error)?;
        // Opening may have crossed an attachment drain. Confirm the original
        // token and mount are still active. Never open a replacement source.
        self.windows_nfs(token, WindowsNfsStep::ObserveUnc(mount))
            .map_err(rename_failure)?;
        source.rename().map_err(|status| {
            let code = match status {
                0xc0000035 => "Exists",
                0xc0000022 => "PermissionDenied",
                _ => "Failed",
            };
            let reason = format!("Windows NFS rename returned NTSTATUS {status:#010x}");
            refused(
                code,
                format!("{reason}. Inspect the Workspace before further changes."),
            )
        })
    }
}

fn rename_failure(error: Box<OperationFailure>) -> SdkRefusal {
    if matches!(&error.cause,OperationCause::Remote(why) if why.code==ControlCode::Invalid) {
        return refused(
            "InvalidInput",
            "expected the active writable Windows UNC attachment",
        );
    }
    failure(error)
}

fn access_error(why: io::Error) -> SdkRefusal {
    let code = match why.kind() {
        io::ErrorKind::InvalidInput => "InvalidInput",
        io::ErrorKind::Unsupported => "Unsupported",
        io::ErrorKind::NotFound => "NotFound",
        io::ErrorKind::PermissionDenied => "PermissionDenied",
        _ => "Failed",
    };
    // A path in the OS error could disclose the export.
    refused(
        code,
        format!(
            "Windows NFS source admission failed ({:?}, OS code {:?})",
            why.kind(),
            why.raw_os_error()
        ),
    )
}
