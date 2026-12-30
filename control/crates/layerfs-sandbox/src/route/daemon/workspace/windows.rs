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
use std::{io, path::Path};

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

    /// Accept a relative source and either a free leaf or a relative
    /// destination with exactly the same parent. Never put a private
    /// share name on a command line.
    pub fn rename_unc_sibling(
        &mut self,
        token: WorkspaceToken,
        mount: u64,
        path: &str,
        name: &str,
    ) -> Result<(), SdkRefusal> {
        let pair = sibling(path, name, true)?;
        self.rename_in_mount(token, mount, None, |_| Ok(pair))
    }

    /// Choose this operation before attempting a mutation. Both paths
    /// must be in the same directory on the live UNC root, or use the
    /// same controller-held DOS alias to that exact root. The controller
    /// must reserve its letter through the result. Never opens via a drive.
    pub fn rename_unc_paths(
        &mut self,
        token: WorkspaceToken,
        mount: u64,
        from: &Path,
        to: &Path,
    ) -> Result<(), SdkRefusal> {
        let drive = match from.as_os_str().as_encoded_bytes() {
            [letter @ b'D'..=b'Z', b':', b'\\', ..] => Some(*letter),
            _ => None,
        };
        self.rename_in_mount(token, mount, drive, |offer| {
            let root = match drive {
                Some(letter) => format!("{}:", char::from(letter)),
                None => offer.unc_root().map_err(|_| invalid_paths())?,
            };
            sibling(below(from, &root)?, below(to, &root)?, false)
        })
    }

    fn rename_in_mount(
        &mut self,
        token: WorkspaceToken,
        mount: u64,
        drive: Option<u8>,
        select: impl FnOnce(&WindowsNfsReply) -> Result<(String, String), SdkRefusal>,
    ) -> Result<(), SdkRefusal> {
        let reply = self
            .windows_nfs(token, WindowsNfsStep::ForRename(mount))
            .map_err(rename_failure)?;
        let endpoint = reply
            .endpoint
            .as_ref()
            .filter(|ep| {
                ep.unc
                    && !ep.read_only
                    && ep.letter.is_none()
                    && reply.token == token
                    && reply.mount == mount
                    && reply.unmount_replies.is_none()
            })
            .ok_or_else(invalid_paths)?;
        let (path, name) = select(&reply)?;
        let alias = if let Some(letter) = drive {
            let root = reply.unc_root().map_err(|_| invalid_paths())?;
            let expected = root.strip_prefix(r"\\").ok_or_else(invalid_paths)?;
            let target = drive_target(letter)?;
            let unc = target
                .to_str()
                .and_then(|s| s.strip_prefix(r"\??\UNC\"))
                .ok_or_else(invalid_paths)?;
            if unc.strip_suffix('\\').unwrap_or(unc) != expected {
                return Err(invalid_paths());
            }
            Some((letter, target))
        } else {
            None
        };
        let host = WindowsNfsEndpoint::unc_host(token);
        let share = endpoint.path.strip_prefix('/').ok_or_else(invalid_paths)?;
        let source = Source::open(host, share, &path, &name).map_err(access_error)?;
        // Opening may have crossed an attachment drain. Confirm the original
        // token and mount are still active. Never open a replacement source.
        self.windows_nfs(token, WindowsNfsStep::ObserveUnc(mount))
            .map_err(rename_failure)?;
        // The drive selects a spelling, never an authority or an open
        // path. A changed mapping cancels this operation before mutation.
        if let Some((letter, original)) = alias {
            if drive_target(letter)? != original {
                return Err(invalid_paths());
            }
        }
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

fn drive_target(letter: u8) -> Result<std::ffi::OsString, SdkRefusal> {
    layerfs_os::windows_drive::target(letter)
        .map_err(|_| refused("Unavailable", "cannot verify the Windows drive mapping"))?
        .ok_or_else(invalid_paths)
}

fn invalid_paths() -> SdkRefusal {
    refused(
        "InvalidInput",
        "expected two sibling names on the active writable Windows UNC attachment",
    )
}

// Use the original spelling. Path::components or canonicalization could
// discard separators or dot components before validation, or follow a link.
fn below<'a>(path: &'a Path, root: &str) -> Result<&'a str, SdkRefusal> {
    path.to_str()
        .and_then(|s| s.strip_prefix(root))
        .and_then(|s| s.strip_prefix('\\'))
        .ok_or_else(invalid_paths)
}

fn sibling(from: &str, to: &str, allow_leaf: bool) -> Result<(String, String), SdkRefusal> {
    let source = from.replace('\\', "/");
    let destination = to.replace('\\', "/");
    let parent = source.rsplit_once('/').map(|(dir, _)| dir);
    let name = match destination.rsplit_once('/') {
        Some((dir, leaf)) if parent == Some(dir) => leaf,
        None if allow_leaf || parent.is_none() => &destination,
        _ => return Err(invalid_paths()),
    };
    windows_rename::validate(&source, name).map_err(access_error)?;
    Ok((source, name.to_owned()))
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
