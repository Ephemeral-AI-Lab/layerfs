//! Verify the current Windows NFS drive in the controller's own logon.
//! The controller supplies its normal mount and unmount operations. It
//! retains custody on any uncertain result. Nothing here replays them.

use layerfs_protocol::daemon::{
    WindowsNfsControl, WindowsNfsEndpoint, WindowsNfsReply, WindowsNfsStep, WorkspaceToken,
};
use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

/// Local attachment evidence. A failure never establishes readiness or grants
/// permission to detach an arbitrary drive. Errors omit the private export.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowsDriveError {
    /// The reply does not describe a valid discovery offer.
    InvalidOffer,
    /// A preflight or ownership lookup failed before a requested operation.
    Query(io::ErrorKind),
    /// The selected slot is already in use.
    Occupied,
    /// An attempted mount lacks a successful result or exact device evidence.
    MountUnknown,
    /// The original target disappeared or changed. Do not unmount it.
    Changed,
    /// A normal unmount was attempted. Its success or slot release is unknown.
    UnmountUnknown,
}

/// An acknowledgement of one local mapping, distinct from daemon readiness.
/// Dropping it performs no operation. Never log the DOS device or share name.
pub struct WindowsNfsDrive {
    token: WorkspaceToken,
    mount: u64,
    letter: u8,
    target: OsString,
}

fn slot(endpoint: &WindowsNfsEndpoint) -> Option<u8> {
    let letter = endpoint.letter?;
    let component = endpoint.path.strip_prefix('/')?;
    (!endpoint.unc
        && endpoint.port != 0
        && (b'D'..=b'Z').contains(&letter)
        && component.len() == 32
        && component
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()))
    .then_some(letter)
}

impl WindowsNfsDrive {
    /// Check an observed device against the entire discovery offer. This
    /// predicate alone cannot certify that the observation is current.
    pub fn matches(endpoint: &WindowsNfsEndpoint, target: &OsStr) -> bool {
        let Some(letter) = slot(endpoint) else {
            return false;
        };
        let Ok(host) = WindowsNfsEndpoint::host(Some(letter)) else {
            return false;
        };
        let Some(target) = target.to_str() else {
            return false;
        };
        let mut parts = target.strip_suffix('\\').unwrap_or(target).splitn(5, '\\');
        let (Some(""), Some(device), Some(provider), Some(marker), Some(remote)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return false;
        };
        let [b';', drive, b':', session @ ..] = marker.as_bytes() else {
            return false;
        };
        device.eq_ignore_ascii_case("Device")
            && provider.eq_ignore_ascii_case("MRxNfs")
            && drive.eq_ignore_ascii_case(&letter)
            && !session.is_empty()
            && session.iter().all(|b| b.is_ascii_graphic() && *b != b'/')
            && remote == format!("{}\\{}", host, &endpoint.path[1..])
    }

    /// After the controller's ordinary-user and reserved-volume checks, make
    /// one attempt on a free slot. The caller must keep the endpoint private,
    /// including from command lines, and report only a confirmed success.
    pub fn attach(
        reply: &WindowsNfsReply,
        mount: impl FnOnce(&WindowsNfsEndpoint) -> io::Result<()>,
    ) -> Result<Self, WindowsDriveError> {
        use WindowsDriveError::*;
        let endpoint = reply
            .endpoint
            .as_ref()
            .filter(|_| reply.mount != 0 && reply.unmount_replies.is_none())
            .ok_or(InvalidOffer)?;
        let letter = slot(endpoint).ok_or(InvalidOffer)?;
        if layerfs_os::windows_drive::target(letter)
            .map_err(|e| Query(e.kind()))?
            .is_some()
        {
            return Err(Occupied);
        }
        mount(endpoint).map_err(|_| MountUnknown)?;
        let target = layerfs_os::windows_drive::target(letter)
            .map_err(|_| MountUnknown)?
            .filter(|value| Self::matches(endpoint, value))
            .ok_or(MountUnknown)?;
        Ok(Self {
            token: reply.token,
            mount: reply.mount,
            letter,
            target,
        })
    }

    /// Recheck the exact current provider, logon marker, address and share
    /// before returning a drive root. A path cannot pin a future mapping.
    pub fn checked_root(&self) -> Result<PathBuf, WindowsDriveError> {
        use WindowsDriveError::*;
        let target = layerfs_os::windows_drive::target(self.letter).map_err(|e| Query(e.kind()))?;
        if target.as_ref() != Some(&self.target) {
            return Err(Changed);
        }
        Ok(PathBuf::from(format!("{}:\\", char::from(self.letter))))
    }

    /// Consume this receipt before one ordinary unmount of a still-matching
    /// drive. Only a successful operation and a fresh observation of vacancy
    /// permit a Detached message. The daemon must still accept that message.
    pub fn detach(
        self,
        unmount: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<WindowsNfsControl, WindowsDriveError> {
        use WindowsDriveError::UnmountUnknown;
        let root = self.checked_root()?;
        unmount(&root).map_err(|_| UnmountUnknown)?;
        if layerfs_os::windows_drive::target(self.letter)
            .map_err(|_| UnmountUnknown)?
            .is_some()
        {
            return Err(UnmountUnknown);
        }
        Ok(WindowsNfsControl {
            token: self.token,
            step: WindowsNfsStep::Detached {
                letter: self.letter,
                mount: self.mount,
            },
        })
    }
}
