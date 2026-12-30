//! The Windows-only, authenticated direct NFSv3 attachment stage. It is not
//! an OS drive, and carries no kernel Ready receipt.
use super::{
    history::{put_token, token},
    WorkspaceToken,
};
use crate::{
    provision::install::ControlError,
    wire::{Reader, Writer},
};
use std::fmt;

// Keep both Windows record directions clear of the shared Commit and
// unmount records. The operation byte inside an attachment is independent.
pub(super) const ATTACHMENT_TAG: u8 = 0xe0;
pub(super) const COMMIT_TAG: u8 = 0xe1;
pub(super) const ATTEMPT_TAG: u8 = 0xe2;

/// An explicit same-export Commit. The trusted controller has quiesced
/// every writer and names the complete set of files needing write-out.
/// Windows must open and flush each file before engine capture.
#[derive(Clone, Eq, PartialEq)]
pub struct WindowsCommit {
    /// The normal, non-forced Commit. Its token identifies the binding.
    pub control: super::CommitControl,
    /// Identity of this one publication, if supplied. Never a replay key.
    pub attempt: Option<layerfs_history::CommitAttempt>,
    /// Exactly the writable UNC attachment returned to this controller.
    pub mount: u64,
    /// Existing regular files relative to that attachment. Private.
    pub files: Vec<String>,
}

impl fmt::Debug for WindowsCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowsCommit")
            .field("token", &self.control.token)
            .field("mount", &self.mount)
            .field("count", &self.files.len())
            .finish_non_exhaustive()
    }
}

impl WindowsCommit {
    fn check(&self) -> Result<(), ControlError> {
        mount(self.mount)?;
        if self.control.force || self.files.is_empty() || self.files.iter().any(String::is_empty) {
            return Err(ControlError("Windows Commit preparation"));
        }
        Ok(())
    }

    pub(super) fn put(&self, out: &mut Writer) -> Result<(), ControlError> {
        self.check()?;
        super::commit::put_commit_control(out, &self.control)?;
        out.put(&self.mount.to_be_bytes())?;
        let count = u16::try_from(self.files.len()).map_err(|_| ControlError("writer count"))?;
        out.put(&count.to_be_bytes())?;
        for file in &self.files {
            out.blob(file.as_bytes())?;
        }
        Ok(())
    }

    pub(super) fn read(
        input: &mut Reader<'_>,
        attempt: Option<layerfs_history::CommitAttempt>,
    ) -> Result<Self, ControlError> {
        let control = super::commit::commit_control(input)?;
        let mount = u64::from_be_bytes(input.array()?);
        let count = u16::from_be_bytes(input.array()?);
        let mut files = Vec::new();
        for _ in 0..count {
            files.push(input.text(crate::wire::LIMIT)?);
        }
        let value = Self {
            control,
            attempt,
            mount,
            files,
        };
        value.check()?;
        Ok(value)
    }
}

/// One operation on a bound Workspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowsNfsControl {
    /// Exact daemon binding.
    pub token: WorkspaceToken,
    /// Access policy or completion of a particular attachment.
    pub step: WindowsNfsStep,
}

/// A direct client must explicitly finish its own attachment before Commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowsNfsStep {
    /// Admit a client that cannot change the Workspace over NFS.
    ReadOnly,
    /// Admit writes into the Workspace, not directly into history.
    ReadWrite,
    /// The controller has closed its direct client. The engine must still
    /// verify the drain. An older mount number cannot finish a successor.
    Finish(u64),
    /// Publish for Windows filesystem access without reserving a drive.
    Unc {
        /// Deny client mutations at the server.
        read_only: bool,
    },
    /// The controller flushed and closed the UNC writers and verified the bytes.
    /// This may end idle redirector connections only for this UNC attachment.
    ClosedUnc(u64),
    /// Destroy the named binding only after this exact UNC export drained.
    UnmountUnc(u64),
    /// Count replies to UMNT for this one UNC mount. Never detaches.
    ObserveUnc(u64),
    /// Return the current writable UNC endpoint to its authenticated
    /// controller for a same-directory rename. No new attachment.
    ForRename(u64),
    /// Offer the export via Portmapper v2 for the specified drive slot.
    /// The foreground controller owns the system mapping.
    Discover {
        /// Uppercase drive letter, D through Z.
        letter: u8,
        /// Enforce read-only access to the export.
        read_only: bool,
    },
    /// The trusted controller checked its own mapping, completed normal
    /// unmount and observed the letter free. The daemon still checks release.
    Detached {
        /// Original discovery slot.
        letter: u8,
        /// Exact engine-issued attachment.
        mount: u64,
    },
}

/// An attachment, its observation or its exact completion. An endpoint is private to the
/// authenticated controller. It never travels in status or observation logs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowsNfsReply {
    /// Binding on which the stage ran.
    pub token: WorkspaceToken,
    /// Engine-issued mount identity within the binding.
    pub mount: u64,
    /// Present only in an ObserveUnc reply, separate from completion.
    pub unmount_replies: Option<u64>,
    /// Only a terminal unmount can confirm that this generation's file is gone.
    /// False conveys no deletion authority, including on older replies.
    pub cleaned: bool,
    /// Returned on admission and to recheck a writable UNC mount for rename.
    pub endpoint: Option<WindowsNfsEndpoint>,
}

/// A TCP export on IPv4 loopback. Contains a bearer capability.
#[derive(Clone, Eq, PartialEq)]
pub struct WindowsNfsEndpoint {
    /// TCP port on the selected loopback address for both MOUNT3 and NFSv3.
    pub port: u16,
    /// Drive slot when discovery was requested. This is not mount status.
    pub letter: Option<u8>,
    /// A private letterless Windows export with its own discovery address.
    pub unc: bool,
    /// Mode enforced by the server.
    pub read_only: bool,
    /// Private MNT path. For writable UNC only its parent can be listed.
    /// Never log the path or put it on a command line.
    pub path: String,
}
impl fmt::Debug for WindowsNfsEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowsNfsEndpoint")
            .field("port", &self.port)
            .field("letter", &self.letter)
            .field("unc", &self.unc)
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}
fn drive(value: u8) -> Result<u8, ControlError> {
    if (b'D'..=b'Z').contains(&value) {
        Ok(value)
    } else {
        Err(ControlError("Windows NFS drive slot"))
    }
}

fn mount(value: u64) -> Result<u64, ControlError> {
    if value == 0 {
        return Err(ControlError("Windows NFS mount identity"));
    }
    Ok(value)
}
impl WindowsNfsControl {
    pub(super) fn put(&self, out: &mut Writer) -> Result<(), ControlError> {
        put_token(out, self.token)?;
        match self.step {
            WindowsNfsStep::ReadOnly => out.byte(1),
            WindowsNfsStep::ReadWrite => out.byte(2),
            WindowsNfsStep::Unc { read_only } => out.byte(if read_only { 7 } else { 8 }),
            WindowsNfsStep::ForRename(id) => {
                out.byte(11)?;
                out.put(&mount(id)?.to_be_bytes())
            }
            WindowsNfsStep::ObserveUnc(id) => {
                out.byte(10)?;
                out.put(&mount(id)?.to_be_bytes())
            }
            WindowsNfsStep::UnmountUnc(id) => {
                out.byte(12)?;
                out.put(&mount(id)?.to_be_bytes())
            }
            WindowsNfsStep::ClosedUnc(id) => {
                out.byte(9)?;
                out.put(&mount(id)?.to_be_bytes())
            }
            WindowsNfsStep::Discover { letter, read_only } => {
                out.byte(if read_only { 4 } else { 5 })?;
                out.byte(drive(letter)?)
            }
            WindowsNfsStep::Detached { letter, mount: id } => {
                out.byte(6)?;
                out.byte(drive(letter)?)?;
                out.put(&mount(id)?.to_be_bytes())
            }
            WindowsNfsStep::Finish(id) => {
                out.byte(3)?;
                out.put(&mount(id)?.to_be_bytes())
            }
        }
    }
    pub(super) fn read(input: &mut Reader<'_>) -> Result<Self, ControlError> {
        Ok(Self {
            token: token(input)?,
            step: match input.byte()? {
                1 => WindowsNfsStep::ReadOnly,
                2 => WindowsNfsStep::ReadWrite,
                tag @ (7 | 8) => WindowsNfsStep::Unc {
                    read_only: tag == 7,
                },
                12 => WindowsNfsStep::UnmountUnc(mount(u64::from_be_bytes(input.array()?))?),
                11 => WindowsNfsStep::ForRename(mount(u64::from_be_bytes(input.array()?))?),
                10 => WindowsNfsStep::ObserveUnc(mount(u64::from_be_bytes(input.array()?))?),
                9 => WindowsNfsStep::ClosedUnc(mount(u64::from_be_bytes(input.array()?))?),
                3 => WindowsNfsStep::Finish(mount(u64::from_be_bytes(input.array()?))?),
                tag @ (4 | 5) => WindowsNfsStep::Discover {
                    letter: drive(input.byte()?)?,
                    read_only: tag == 4,
                },
                6 => WindowsNfsStep::Detached {
                    letter: drive(input.byte()?)?,
                    mount: mount(u64::from_be_bytes(input.array()?))?,
                },
                _ => return Err(ControlError("Windows NFS stage")),
            },
        })
    }
}
const PATH_BYTES: usize = 33;
const WINDOWS_PARENT: &str = "/layerfs";
const UNC_PATH_BYTES: usize = WINDOWS_PARENT.len() + PATH_BYTES;

impl WindowsNfsEndpoint {
    /// Both Portmapper transports and the data socket use this IPv4
    /// address. GETPORT cannot distinguish exports by path.
    pub fn host(letter: Option<u8>) -> Result<std::net::Ipv4Addr, ControlError> {
        let last = match letter {
            None => 1,
            Some(value) => 1 + (b'Z' - drive(value)?),
        };
        Ok(std::net::Ipv4Addr::new(127, 0, 0, last))
    }

    /// Separate UNC discovery from every 127.0.0.x drive. The address
    /// is public. The complete path remains private to the controller.
    pub fn unc_host(token: WorkspaceToken) -> std::net::Ipv4Addr {
        let id = token.workspace.to_bytes();
        std::net::Ipv4Addr::new(127, 0, 1 + id[0] % 254, 1 + id[2] % 254)
    }

    fn check(&self) -> Result<(), ControlError> {
        let path = if self.unc && !self.read_only {
            self.path.strip_prefix(WINDOWS_PARENT).unwrap_or(&self.path)
        } else {
            &self.path
        };
        if self.port == 0
            || (self.unc && self.letter.is_some())
            || path.len() != PATH_BYTES
            || !path.strip_prefix('/').is_some_and(|name| {
                name.bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
        {
            return Err(ControlError("Windows NFS endpoint"));
        }
        Ok(())
    }
}
impl WindowsNfsReply {
    /// Construct a private path only from a complete UNC offer.
    /// Never include the returned string in logs or process arguments.
    pub fn unc_root(&self) -> Result<String, ControlError> {
        mount(self.mount)?;
        let endpoint = self
            .endpoint
            .as_ref()
            .filter(|v| v.unc && self.unmount_replies.is_none() && !self.cleaned)
            .ok_or(ControlError("Windows UNC offer"))?;
        endpoint.check()?;
        Ok(format!(
            r"\\{}\{}",
            WindowsNfsEndpoint::unc_host(self.token),
            endpoint.path[1..].replace('/', r"\")
        ))
    }

    pub(super) fn put(&self, out: &mut Writer) -> Result<(), ControlError> {
        put_token(out, self.token)?;
        out.put(&mount(self.mount)?.to_be_bytes())?;
        if self.cleaned {
            if self.endpoint.is_some() || self.unmount_replies.is_some() {
                return Err(ControlError("unexpected Windows cleanup evidence"));
            }
            return out.byte(13);
        }
        if let Some(count) = self.unmount_replies {
            if self.endpoint.is_some() {
                return Err(ControlError("unexpected Windows UNC endpoint"));
            }
            out.byte(10)?;
            out.put(&count.to_be_bytes())
        } else if let Some(endpoint) = &self.endpoint {
            endpoint.check()?;
            if endpoint.unc {
                // The longer writable offer has its own tag. Never let an
                // older peer treat the public share as the private root.
                out.byte(match (endpoint.read_only, endpoint.path.len()) {
                    (true, _) => 7,
                    (false, UNC_PATH_BYTES) => 12,
                    _ => 8,
                })?;
            } else if let Some(letter) = endpoint.letter {
                out.byte(if endpoint.read_only { 4 } else { 5 })?;
                out.byte(drive(letter)?)?;
            } else {
                out.byte(if endpoint.read_only { 1 } else { 2 })?;
            }
            out.put(&endpoint.port.to_be_bytes())?;
            out.put(endpoint.path.as_bytes())
        } else {
            out.byte(3)
        }
    }
    pub(super) fn read(input: &mut Reader<'_>) -> Result<Self, ControlError> {
        let token = token(input)?;
        let mount = mount(u64::from_be_bytes(input.array()?))?;
        let mut unmount_replies = None;
        let tag = input.byte()?;
        let endpoint = match tag {
            10 => {
                unmount_replies = Some(u64::from_be_bytes(input.array()?));
                None
            }
            tag @ (1 | 2 | 4 | 5 | 7 | 8 | 12) => {
                let endpoint = WindowsNfsEndpoint {
                    unc: matches!(tag, 7 | 8 | 12),
                    letter: if matches!(tag, 4 | 5) {
                        Some(drive(input.byte()?)?)
                    } else {
                        None
                    },
                    port: u16::from_be_bytes(input.array()?),
                    read_only: matches!(tag, 1 | 4 | 7),
                    path: std::str::from_utf8(input.take(if tag == 12 {
                        UNC_PATH_BYTES
                    } else {
                        PATH_BYTES
                    })?)
                    .map_err(|_| ControlError("Windows NFS path"))?
                    .to_owned(),
                };
                endpoint.check()?;
                Some(endpoint)
            }
            3 | 13 => None,
            _ => return Err(ControlError("Windows NFS reply stage")),
        };
        Ok(Self {
            token,
            mount,
            endpoint,
            unmount_replies,
            cleaned: tag == 13,
        })
    }
}
