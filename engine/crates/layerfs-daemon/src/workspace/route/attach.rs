//! One Attach admission, target reservation and overlay mount for both kernel routes.
use super::super::{
    kernel::{Kernel, MountPoint},
    registry::{bound_mut, UnwindGuard, Work},
    Failure, Service, Success,
};
use crate::store::BoundWorkspace;
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{ControlCode, ReadyMount, Reply, WorkspaceToken};
use std::{path::Path, sync::Arc};

/// Which owner remains after a refused Attach.
pub(in crate::workspace) enum Stop {
    Unattached(Failure),
    /// The engine mount or the client mount outcome is unknown. Keep the target.
    Broken(Kernel, Failure),
    #[cfg(target_os = "linux")]
    Mounted(Box<layerfs_fuse::session::KernelSession>, String),
    #[cfg(target_os = "linux")]
    Retiring(Failure),
}

impl Stop {
    fn engine(failure: Failure) -> Self {
        if failure.uncertain() {
            Self::Broken(Kernel::Unattached, failure)
        } else {
            Self::Unattached(failure)
        }
    }
}

impl Service {
    pub(in crate::workspace) fn attach_kernel(
        &self,
        token: WorkspaceToken,
        binding: layerfs_history::BranchSnapshot,
        writeback: bool,
        attach: impl FnOnce(&Arc<BoundWorkspace>) -> Result<(Kernel, ReadyMount), Stop>,
    ) -> Result<Success, Failure> {
        let workspace = self.admit_attach(token, writeback)?;
        let mut custody = UnwindGuard::custody(self, token);
        #[cfg(feature = "daemon-fault")]
        crate::workspace::fault::hit(crate::workspace::fault::FaultPoint::AttachMount);
        let outcome = match attach(&workspace) {
            Ok((kernel, ready)) => {
                self.settle(token, kernel, Work::Idle);
                Ok(Success::reply(Reply::Mounted {
                    token,
                    binding,
                    ready: Some(Box::new(ready)),
                }))
            }
            Err(Stop::Broken(kernel, failure)) => {
                self.settle(token, kernel, Work::Broken { local: false });
                // A broken entry stays in the daemon for explicit cleanup;
                // answer Unknown so control keeps its Workspace record.
                let failure = match failure {
                    Failure::Kernel(mut k) if k.code != ControlCode::Unknown => {
                        k.code = ControlCode::Unknown;
                        Failure::Kernel(k)
                    }
                    other => other,
                };
                Err(failure)
            }
            Err(Stop::Unattached(failure)) => {
                self.settle(token, Kernel::Unattached, Work::Idle);
                if matches!(&failure, Failure::Kernel(kernel) if kernel.phase == "attach:writeback")
                {
                    self.refuse_writeback(
                        token,
                        "the kernel does not offer the FUSE writeback cache",
                    )
                } else {
                    // Undo the fresh binding synchronously before answering so
                    // no unattached Workspace or Store row remains.
                    match self
                        .claim_unattached(token, false)
                        .and_then(|ws| self.finish_unattached(token, ws))
                    {
                        Ok(_) => Err(failure),
                        Err(rollback) => Err(Failure::kernel(
                            ControlCode::Unknown,
                            "mount:rollback",
                            format!(
                                "{}; releasing the fresh binding failed too: {}",
                                failure.wire().detail,
                                rollback.wire().detail
                            ),
                        )),
                    }
                }
            }
            #[cfg(target_os = "linux")]
            Err(Stop::Retiring(failure)) => Err(failure),
            #[cfg(target_os = "linux")]
            Err(Stop::Mounted(session, detail)) => {
                use super::super::{
                    fuse::dispatcher::Attached, registry::Detach, teardown::forced::STILL_MOUNTED,
                };
                use layerfs_protocol::daemon::CommitKnowledge;

                let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
                let value = bound_mut(&mut entries, token)?;
                value.revoke().detach = Detach::Retryable(CommitKnowledge::Absent);
                value.kernel = Kernel::Ready(Box::new(Attached::new(*session, None)));
                Err(Failure::kernel(ControlCode::Unknown, STILL_MOUNTED, detail))
            }
        };
        custody.disarm();
        outcome
    }

    /// Reserve an explicit target before any kernel effect. Prepare the root and
    /// authoritative serial range under one operation, before requests can create.
    pub(in crate::workspace) fn prepare_mount(
        &self,
        workspace: &BoundWorkspace,
        mounts: &Path,
        binding: (WorkspaceToken, Option<&str>, Option<&str>),
        writeback: bool,
    ) -> Result<(MountPoint, KernelMount), Stop> {
        let point = self
            .mount_point(mounts, binding)
            .map_err(Stop::Unattached)?;
        let operation = workspace
            .operation()
            .map_err(|error| Stop::Unattached(Failure::Workspace(error)))?;
        let root = operation
            .workspace()
            .base()
            .map(|base| base.root().root_inode().serial())
            .map_err(|error| Stop::Unattached(Failure::Workspace(error)))?;
        if let Err(error) = operation.workspace().prepare_serials(operation.ports()) {
            let failure = match operation.ports().failure().ok().flatten().as_deref() {
                Some(crate::store::PortError::History(error)) => Failure::History(error.clone()),
                _ => Failure::Workspace(error),
            };
            return Err(Stop::engine(failure));
        }
        drop(operation);
        // FUSE creates its own directory. The NFS client needs one before mount.
        let create = self.serves_nfs() && !point.adopted;
        if create {
            std::fs::create_dir(&point.directory).map_err(|error| {
                Stop::Unattached(Failure::kernel(
                    ControlCode::Failed,
                    "attach:directory",
                    format!("mount directory {}: {error}", point.directory),
                ))
            })?;
        }
        let mount = self
            .job(workspace.route(), |client, route| {
                client.kernel_mount_named(route, root, writeback)
            })
            .map_err(|failure| {
                if create {
                    drop(std::fs::remove_dir(&point.directory));
                }
                Stop::engine(failure)
            })?;
        Ok((point, mount))
    }

    /// Poison recovery stores this exact owner only; a poisoned registry never
    /// authorizes another product operation.
    fn settle(&self, token: WorkspaceToken, kernel: Kernel, activity: Work) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(binding) = bound_mut(&mut entries, token) {
            if activity == Work::Idle && matches!(kernel, Kernel::Unattached) {
                binding.attach_started = false;
                binding.target = None;
            }
            binding.kernel = kernel;
            binding.enter(activity);
            binding.epoch = binding.epoch.saturating_add(1);
        }
    }
}
