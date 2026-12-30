//! Kernel half of one registry entry and its bounded status block.
use layerfs_protocol::daemon::{MountPhase, MountStatus, WorkspaceToken};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

/// Declared kernel serving inputs, assembled once by the application.
#[derive(Clone, Debug)]
pub struct KernelConfig {
    /// Existing daemon-owned directory; each mount is a new child of it.
    pub mounts: PathBuf,
    /// Daemon identity recorded as every mount's owner.
    pub owner_uid: u32,
    pub owner_gid: u32,
    /// Runtime command identity presented as every inode's owner.
    pub command_uid: u32,
    pub command_gid: u32,
    /// Observation deadline for all-loop serving during Attach.
    pub ready_wait: Duration,
    /// Observation deadline for loop joins and request drain.
    pub drain_wait: Duration,
    /// Control tree each connection's abort control is bound from.
    pub control: PathBuf,
    /// Who makes each mount: the daemon itself, or `fusermount3` for an
    /// ordinary user (the `fuse-user` route).
    #[cfg(target_os = "linux")]
    pub mounting: layerfs_fuse::mount::Mounting,
}
/// Kernel serving is a Linux capability; elsewhere it cannot be constructed.
#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
pub enum KernelServing {}
#[cfg(target_os = "linux")]
pub use super::fuse::dispatcher::KernelServing;

/// A Workspace's mount point under the mount home `mounts`: the folder of
/// its name when its attach carries one (#846), so one name mounted again
/// lands on one path; else its namespace's, which this daemon never
/// reuses. Each is created exclusively by its attach: a folder an earlier
/// mount of that name has not released yet refuses it.
fn mount_directory(mounts: &Path, token: WorkspaceToken, name: Option<&str>) -> PathBuf {
    match name {
        Some(name) => mounts.join(name),
        None => mounts.join(token.namespace.to_string()),
    }
}

/// A named mount point that is still there refuses the attach `Busy`
/// before any effect (#846): an earlier mount of that name has not been
/// unmounted, or its folder not removed. Its exclusive create would refuse
/// it too; this says why. A numbered point is new by construction.
fn named_point_free(directory: &Path, name: Option<&str>) -> Result<(), super::Failure> {
    if name.is_none() || std::fs::symlink_metadata(directory).is_err() {
        return Ok(());
    }
    Err(super::Failure::Kernel(Box::new(
        super::receipts::KernelFailure {
            code: layerfs_protocol::daemon::ControlCode::Busy,
            phase: "attach:directory",
            detail: format!(
                "Workspace mount point {} is still there: an earlier mount of this name \
                 has not been released; unmount it, or mount under another name",
                directory.display()
            ),
            evidence: None,
        },
    )))
}

/// Where one Attach mounts. A point under the mount home is created by the
/// attach and removed at its unmount; an adopted one (host mode `--path`)
/// is an existing empty directory, mounted on as it is and always kept,
/// and held in this daemon's [`Targets`] until its Workspace detaches.
#[derive(Debug)]
pub(crate) struct MountPoint {
    pub path: PathBuf,
    pub adopted: bool,
    /// The hold on an adopted point; the attach hands it to its binding.
    pub reserved: Option<Reserved>,
}
impl MountPoint {
    /// The mount home's folder of `name` (#846) or of the namespace, after
    /// [`named_point_free`]; or the explicit `target`, after [`Targets::reserve`].
    pub(crate) fn select(
        mounts: &Path,
        targets: &Targets,
        (token, name, target): (WorkspaceToken, Option<&str>, Option<&str>),
    ) -> Result<Self, super::Failure> {
        if let Some(target) = target {
            let reserved = targets.reserve(Path::new(target))?;
            return Ok(Self {
                path: reserved.path.clone(),
                adopted: true,
                reserved: Some(reserved),
            });
        }
        let path = mount_directory(mounts, token, name);
        named_point_free(&path, name)?;
        Ok(Self {
            path,
            adopted: false,
            reserved: None,
        })
    }
}
/// 9p's `statfs` type: WSL2 serves the Windows drives under `/mnt` with it.
#[cfg(target_os = "linux")]
const V9FS_MAGIC: u64 = 0x0102_1997;

/// Whether `path` is on a 9p filesystem, where fusermount3 mounts nothing.
/// A `statfs` that fails decides nothing here: the checks after it report.
#[cfg(target_os = "linux")]
fn on_9p(path: &Path) -> bool {
    nix::sys::statfs::statfs(path).is_ok_and(|stat| stat.filesystem_type().0 as u64 == V9FS_MAGIC)
}

/// The explicit mount points this daemon's Workspaces hold, from the check
/// that admitted each to its detach: two attaches never share one.
#[derive(Clone, Debug, Default)]
pub(crate) struct Targets(Arc<Mutex<BTreeSet<PathBuf>>>);
/// One held explicit mount point; dropping it releases it with no I/O,
/// under the set's lock alone, which no filesystem call ever holds.
#[derive(Debug)]
pub(crate) struct Reserved {
    targets: Targets,
    path: PathBuf,
}
impl Drop for Reserved {
    fn drop(&mut self) {
        if let Ok(mut held) = self.targets.0.lock() {
            held.remove(&self.path);
        }
    }
}
impl Targets {
    /// An explicit mount point is refused `Invalid` at `attach:target`
    /// before any kernel effect unless it is an existing directory (not a
    /// symbolic link) with no entry, on its parent's filesystem (not already
    /// a mount point), not on 9p (a WSL2 Windows drive, on Linux), and no
    /// Workspace of this daemon holds it. The hold
    /// names the canonical path, the one the kernel's mount table names.
    /// Every filesystem check runs outside this set's lock, which is held
    /// only to read or change the set: a target under a hung mount stalls
    /// this attach alone, and a release ([`Reserved`]'s drop, which may run
    /// under the registry lock) never waits on I/O. Two attaches that both
    /// pass the checks meet at the insert, where the second is refused.
    #[cfg(windows)]
    pub(crate) fn reserve(&self, _target: &Path) -> Result<Reserved, super::Failure> {
        Err(super::Failure::kernel(
            layerfs_protocol::daemon::ControlCode::Invalid,
            "attach:target",
            "Windows NFS does not take a Unix mount directory",
        ))
    }

    #[cfg(unix)]
    pub(crate) fn reserve(&self, target: &Path) -> Result<Reserved, super::Failure> {
        let refused = |detail: String| {
            super::Failure::Kernel(Box::new(super::receipts::KernelFailure {
                code: layerfs_protocol::daemon::ControlCode::Invalid,
                phase: "attach:target",
                detail,
                evidence: None,
            }))
        };
        let shown = target.display();
        let taken = |path: &PathBuf| -> Result<(), super::Failure> {
            let held = self.0.lock().map_err(|_| super::Failure::Poisoned)?;
            if held.contains(path) {
                return Err(refused(format!(
                    "mount target {shown} is held by another Workspace of this daemon"
                )));
            }
            Ok(())
        };
        let metadata = match std::fs::symlink_metadata(target) {
            Ok(metadata) if metadata.is_dir() => metadata,
            Ok(_) => return Err(refused(format!("mount target {shown} is not a directory"))),
            Err(error) => return Err(refused(format!("mount target {shown}: {error}"))),
        };
        let path = std::fs::canonicalize(target)
            .map_err(|error| refused(format!("mount target {shown}: {error}")))?;
        #[cfg(target_os = "linux")]
        if on_9p(&path) {
            return Err(refused(format!(
                "mount target {shown} is on a 9p filesystem (WSL2 serves the Windows drives \
                 under /mnt with it), where fusermount3 does not mount; choose an empty folder \
                 on the Linux filesystem, such as one under your home"
            )));
        }
        // Held already: refused before the target's contents are read.
        taken(&path)?;
        use std::os::unix::fs::MetadataExt;
        let parent = path.parent().map(std::fs::metadata);
        if !matches!(parent, Some(Ok(parent)) if parent.dev() == metadata.dev()) {
            return Err(refused(format!(
                "mount target {shown} is already a mount point"
            )));
        }
        #[cfg(target_os = "linux")]
        if layerfs_fuse::mount::is_mount_point(&path)
            .map_err(|error| refused(format!("mount target {shown}: {error}")))?
        {
            return Err(refused(format!(
                "mount target {shown} is already a mount point"
            )));
        }
        let empty = std::fs::read_dir(target)
            .map(|mut entries| entries.next().is_none())
            .map_err(|error| refused(format!("mount target {shown}: {error}")))?;
        if !empty {
            return Err(refused(format!("mount target {shown} is not empty")));
        }
        let mut held = self.0.lock().map_err(|_| super::Failure::Poisoned)?;
        if !held.insert(path.clone()) {
            return Err(refused(format!(
                "mount target {shown} is held by another Workspace of this daemon"
            )));
        }
        drop(held);
        Ok(Reserved {
            targets: self.clone(),
            path,
        })
    }
}

/// The registry is the sole authority for which connection an entry owns.
pub(crate) enum Kernel {
    Unattached,
    #[cfg(target_os = "linux")]
    Ready(Box<super::fuse::dispatcher::Attached>),
    /// NFS route: a serving export the host client has mounted, kept from
    /// Attach until it is stopped and its engine mount revoked.
    Exported(Arc<super::nfs::export::Exported>),
}
impl Kernel {
    /// Why the mount this entry owns stopped serving: a FUSE request that
    /// failed for good, or an NFS call that panicked, after which every later
    /// one is refused. An unconfirmed NFS Attach is also terminal.
    pub(super) fn stopped_by(&self) -> Option<String> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Ready(attached) => attached.observer.stopped_by(),
            Self::Exported(exported) if exported.tracked.is_none() => {
                Some("NFS mount helper outcome unknown".into())
            }
            Self::Exported(exported) => exported.server.fenced(),
            Self::Unattached => None,
        }
    }
    /// Whether this entry still owns a client-visible mount a refused
    /// detach left in place, which only a later ticket may detach again.
    pub(super) fn mounted(&self) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            Self::Ready(attached) => attached.session.is_some(),
            Self::Exported(_) => true,
            Self::Unattached => false,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn session(&self) -> Option<&layerfs_fuse::session::KernelSession> {
        match self {
            Self::Ready(attached) => attached.session.as_ref(),
            _ => None,
        }
    }
}

impl super::registry::Binding {
    /// An unconfirmed attach retains the target even if no session came back.
    pub(super) fn attaching(&self) -> bool {
        match &self.kernel {
            Kernel::Unattached => self.attach_started && self.retirement.is_none(),
            Kernel::Exported(exported) => exported.tracked.is_none(),
            #[cfg(target_os = "linux")]
            Kernel::Ready(_) => false,
        }
    }
    /// Maintained observations only: no syscall, SQL job or kernel request.
    pub(super) fn mount_status(&self) -> MountStatus {
        let plain = |phase| MountStatus {
            phase,
            ready: None,
            detached: false,
            work: None,
        };
        if self.attaching() {
            return plain(MountPhase::Attaching);
        }
        match &self.kernel {
            Kernel::Unattached => plain(MountPhase::Unattached),
            Kernel::Exported(exported) => super::nfs::export::block(exported),
            #[cfg(target_os = "linux")]
            Kernel::Ready(attached) => {
                let facts = attached.observer.facts();
                MountStatus {
                    phase: if attached.ready.is_some() && attached.session.is_some() {
                        MountPhase::Ready
                    } else {
                        MountPhase::Unmounting
                    },
                    ready: attached.ready.clone(),
                    detached: facts.detached,
                    work: Some(super::fuse::dispatcher::work(&facts)),
                }
            }
        }
    }
}
/// Control detail fields are bounded; the original stays in daemon custody.
pub(super) fn bounded(detail: &str) -> String {
    let mut end = detail.len().min(2048);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    detail[..end].to_owned()
}
