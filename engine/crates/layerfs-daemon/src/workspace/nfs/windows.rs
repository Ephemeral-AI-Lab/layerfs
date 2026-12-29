//! The TCP stage of a Windows NFS Attach. The daemon holds Attach
//! admission until its local controller has finished the client and drained
//! this export. No Windows drive mapping or kernel Ready receipt is inferred.
use super::{
    custody::ExportKept,
    export::{kernel_failure, prepare_root, Stop},
    helper::export_path,
};
use crate::store::BoundWorkspace;
use crate::workspace::Success;
use crate::workspace::{
    kernel::Kernel,
    registry::{bound_mut, Work},
    Failure, Service,
};
use layerfs_nfs::{ExportConfig, Released, Server};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{
    Activity, ControlCode, Reply, TeardownStage, WindowsCommit, WindowsNfsControl,
    WindowsNfsEndpoint, WindowsNfsReply, WindowsNfsStep, WorkspaceToken,
};
use std::{
    net::{SocketAddr, TcpListener},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// Enforced at the NFS procedure boundary, independently of the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsNfsAccess {
    /// Refuse mutations with NFS3ERR_ROFS.
    ReadOnly,
    /// Publish mutations to this binding's overlay.
    ReadWrite,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Target {
    Direct,
    Drive(u8),
    Unc,
}
impl Target {
    fn letter(self) -> Option<u8> {
        match self {
            Self::Drive(letter) => Some(letter),
            _ => None,
        }
    }
}

/// A private, direct NFSv3 endpoint during Windows attachment. Keep it with
/// the daemon's trusted local controller. No portmapper or drive is installed.
/// Losing the endpoint without an explicit finish leaves retained custody.
#[must_use = "finish the direct client explicitly or the Workspace stays retained"]
pub struct WindowsNfs<'a> {
    service: &'a Service,
    token: WorkspaceToken,
    workspace: Arc<BoundWorkspace>,
    mount: KernelMount,
    target: Target,
    server: Option<Server>,
}

impl Service {
    /// Start the Windows TCP stage over an existing daemon binding. This is
    /// separate from the Unix helper and cannot acknowledge a host attachment.
    /// Commit and unmount stay blocked while the controller owns the endpoint.
    pub fn prepare_windows_nfs(
        &self,
        token: WorkspaceToken,
        access: WindowsNfsAccess,
        uid: u32,
        gid: u32,
    ) -> Result<WindowsNfs<'_>, Failure> {
        self.prepare_windows_target(token, access, uid, gid, Target::Direct)
    }

    fn prepare_windows_target(
        &self,
        token: WorkspaceToken,
        access: WindowsNfsAccess,
        uid: u32,
        gid: u32,
        target: Target,
    ) -> Result<WindowsNfs<'_>, Failure> {
        let host = match target {
            Target::Unc => WindowsNfsEndpoint::unc_host(token),
            _ => WindowsNfsEndpoint::host(target.letter())
                .map_err(|_| Failure::Rejected(ControlCode::Invalid, "Windows NFS drive slot"))?,
        };
        if self.kernel.is_some() || self.export.is_some() {
            return Err(Failure::Rejected(
                ControlCode::Invalid,
                "a kernel route is already configured",
            ));
        }
        let workspace = self.admit_export(token)?;
        self.guard_custody(token, || {
            self.prepare_windows_admitted(token, workspace, access, (uid, gid), host, target)
                .map_err(|stop| self.settle_export_failure(token, stop))
        })
    }

    fn prepare_windows_admitted(
        &self,
        token: WorkspaceToken,
        workspace: Arc<BoundWorkspace>,
        access: WindowsNfsAccess,
        (uid, gid): (u32, u32),
        host: std::net::Ipv4Addr,
        target: Target,
    ) -> Result<WindowsNfs<'_>, Stop> {
        let root = prepare_root(&workspace)?;
        let mount = self
            .job(workspace.route(), |owner, route| {
                owner.kernel_mount(route, root)
            })
            .map_err(Stop::from_failure)?;
        let started = export_path().and_then(|mut path| {
            // Expose only a fixed, empty parent to Windows share discovery.
            // The existing random name is still private to the controller.
            if target == Target::Unc && access != WindowsNfsAccess::ReadOnly {
                path.insert_str(0, "/layerfs");
            }
            let mut config = ExportConfig::writable(path, uid, gid);
            config.read_only = access == WindowsNfsAccess::ReadOnly;
            config.windows_client = target != Target::Direct;
            let start = if target == Target::Unc {
                Server::start_windows_unc
            } else {
                Server::start
            };
            start(
                TcpListener::bind((host, 0))?,
                Arc::new(crate::Mounted(workspace.clone())),
                mount,
                config,
            )
        });
        let mut server = started.map_err(|error| {
            self.unwind_export(
                &workspace,
                mount,
                None,
                kernel_failure(ControlCode::Failed, "attach:export", error.to_string()),
            )
        })?;
        if target != Target::Direct {
            if let Err(error) = server.publish_port(111) {
                let released = server.shutdown();
                if !server.joined() || released.retained != 0 {
                    return Err(Stop::Retained(Box::new(ExportKept {
                        ready: None,
                        stage: TeardownStage::Requests,
                        detail: "Windows NFS discovery startup could not release the export".into(),
                        work: None,
                        exported: None,
                        evidence: Box::new((mount, released, error)),
                        forced: None,
                        helper_ended: false,
                    })));
                }
                return Err(self.unwind_export(
                    &workspace,
                    mount,
                    Some(released),
                    kernel_failure(ControlCode::Failed, "attach:portmapper", error.to_string()),
                ));
            }
        }
        // Once any mutation could have arrived, the normal dirty check must
        // run even after the direct client leaves and the kernel is revoked.
        {
            let mark =
                self.entries
                    .lock()
                    .map_err(|_| Failure::Poisoned)
                    .and_then(|mut entries| {
                        bound_mut(&mut entries, token)?.attached = true;
                        Ok(())
                    });
            if let Err(failure) = mark {
                let released = server.stop();
                return Err(self.unwind_export(&workspace, mount, Some(released), failure));
            }
        }
        Ok(WindowsNfs {
            service: self,
            token,
            workspace,
            mount,
            target,
            server: Some(server),
        })
    }
}
impl WindowsNfs<'_> {
    /// This export's loopback TCP address.
    pub fn address(&self) -> SocketAddr {
        self.server.as_ref().expect("active export").local_addr()
    }
    /// A private MOUNT path for the one intended client. Never log it.
    pub fn path(&self) -> &str {
        self.server.as_ref().expect("active export").path()
    }

    /// Called only after the synchronous direct client has finished all its
    /// calls and closed its transport. This cannot prove an OS client flush.
    /// Stop admission, release the NFS kernel and revoke the engine mount.
    /// The existing control Commit and clean-unmount checks apply afterwards.
    pub fn finish(mut self) -> Result<Released, Failure> {
        let server = self.server.take().expect("active export");
        self.service
            .guard_custody(self.token, || self.finish_direct(server))
    }
    fn finish_direct(&self, mut server: Server) -> Result<Released, Failure> {
        // Only the corresponding authenticated acknowledgement may end a
        // published endpoint. UNC permits idle redirector sockets to remain.
        let sealed = match self.target {
            Target::Direct => Ok(()),
            _ => server.stop_discovery(),
        }
        .and_then(|()| match self.target {
            Target::Unc => server.seal_unc(),
            _ => server.seal_direct(std::time::Duration::from_secs(2)),
        });
        if let Err(error) = sealed {
            // A request can still be inside the filesystem. Stop the
            // transport and retain the kernel without joining that request.
            return Err(self.keep(
                TeardownStage::Detach,
                "Windows NFS client did not finish",
                Box::new((self.mount, server.interrupt(), error)),
            ));
        }
        let released = server.shutdown();
        if !server.joined() || released.retained != 0 {
            return Err(self.keep(
                TeardownStage::Requests,
                "Windows NFS drain incomplete",
                Box::new((self.mount, released)),
            ));
        }
        if let Err(failure) = self.service.job(self.workspace.route(), |owner, route| {
            owner.kernel_revoke(route, self.mount)
        }) {
            return Err(self.keep(
                TeardownStage::Revoke,
                "Windows NFS engine revoke failed",
                Box::new((self.mount, released, failure)),
            ));
        }
        if let Ok(mut last) = self.service.released.lock() {
            *last = Some((self.token, released));
        }
        self.service
            .settle(self.token, Kernel::Unattached, Work::Idle);
        Ok(released)
    }
    fn keep(
        &self,
        stage: TeardownStage,
        detail: &str,
        evidence: Box<dyn std::fmt::Debug + Send>,
    ) -> Failure {
        self.service.settle_kept(
            self.token,
            ExportKept {
                ready: None,
                stage,
                detail: detail.into(),
                work: None,
                exported: None,
                evidence,
                forced: None,
                helper_ended: false,
            },
        )
    }
}
impl Drop for WindowsNfs<'_> {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            self.keep(
                TeardownStage::Detach,
                "Windows NFS client completion unknown",
                Box::new((self.mount, server.interrupt())),
            );
        }
    }
}

/// After admission the binding holds the actual server. No second binding
/// or side registry, and no self-reference to the controlling Service.
pub(crate) struct Direct {
    mount: KernelMount,
    target: Target,
    server: Server,
    // A replaced client view that could not be confirmed permits observation
    // and verified closure, never another live Commit or rename.
    stale: AtomicBool,
}
impl crate::workspace::registry::Binding {
    /// Installation succeeded locally, but the Windows reader still
    /// needs to drain. Only status and verified close are safe here.
    pub(in crate::workspace) fn windows_needs_close(&self) -> bool {
        self.pending_nfs
            .as_ref()
            .is_some_and(|active| active.stale.load(Ordering::Acquire))
    }

    fn windows_writer(&self, request: &WindowsCommit) -> Result<&Arc<Direct>, Failure> {
        self.pending_nfs
            .as_ref()
            .filter(|active| {
                matches!(self.kernel, Kernel::Attaching)
                    && active.target == Target::Unc
                    && active.mount.owner_id() == request.mount
                    && !active.server.read_only()
                    && !request.control.force
            })
            .ok_or(Failure::Rejected(
                ControlCode::Invalid,
                "expected the current writable UNC export",
            ))
    }
}

impl Service {
    /// Admit only the exact writable offer. No server or Windows I/O runs
    /// under the registry lock. Other Workspaces can prepare independently.
    pub(in crate::workspace) fn admit_windows_commit(
        &self,
        request: &WindowsCommit,
    ) -> Result<(Arc<BoundWorkspace>, Arc<Direct>), Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let binding = bound_mut(&mut entries, request.control.token)?;
        if let Some(cause) = binding.broken() {
            return Err(crate::workspace::registry::broken(cause));
        }
        let active = binding.windows_writer(request)?;
        if active.stale.load(Ordering::Acquire) {
            return Err(Failure::Rejected(
                ControlCode::Busy,
                "verify client closure after the previous install",
            ));
        }
        if binding.activity() != Activity::Attaching {
            crate::workspace::registry::idle(binding)?;
            return Err(Failure::Rejected(
                ControlCode::Busy,
                "UNC attachment not active",
            ));
        }
        let active = active.clone();
        binding.enter(Work::Commit("flush"));
        binding.epoch = binding.epoch.saturating_add(1);
        Ok((binding.workspace.clone(), active))
    }

    /// A merge can replace an open inode or directory. Forget implicit
    /// descriptors before acknowledging installation, as for the Unix export.
    pub(in crate::workspace) fn installed_windows_export(
        &self,
        token: WorkspaceToken,
    ) -> Result<bool, Failure> {
        let active = {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            crate::workspace::registry::bound(&entries, token)?
                .pending_nfs
                .clone()
        };
        let Some(active) = active else {
            return Ok(false);
        };
        active.stale.store(true, Ordering::Release);
        active.server.installed().map_err(|error| {
            kernel_failure(ControlCode::Failed, "commit:invalidate", error.to_string())
        })?;
        active.observe_new_grant(token)?;
        active.stale.store(false, Ordering::Release);
        Ok(true)
    }

    pub(in crate::workspace) fn windows_nfs_control(
        &self,
        control: WindowsNfsControl,
    ) -> Result<Success, Failure> {
        let Some((uid, gid)) = self.windows_identity else {
            return Err(Failure::Rejected(
                ControlCode::Invalid,
                "Windows NFS control unavailable",
            ));
        };
        let token = control.token;
        let reply = match control.step {
            WindowsNfsStep::ObserveUnc(mount) | WindowsNfsStep::ForRename(mount) => {
                let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
                let binding = crate::workspace::registry::bound(&entries, token)?;
                let Some(active) = binding.pending_nfs.as_ref().filter(|active| {
                    binding.activity() == Activity::Attaching
                        && matches!(binding.kernel, Kernel::Attaching)
                        && active.target == Target::Unc
                        && active.mount.owner_id() == mount
                }) else {
                    return Err(Failure::Rejected(
                        ControlCode::Invalid,
                        "Windows UNC export not current",
                    ));
                };
                if matches!(control.step, WindowsNfsStep::ForRename(_)) {
                    if active.stale.load(Ordering::Acquire)
                        || active.server.read_only()
                        || !active.server.serving()
                    {
                        return Err(Failure::Rejected(
                            ControlCode::Invalid,
                            "a live writable UNC export is required",
                        ));
                    }
                    WindowsNfsReply {
                        token,
                        mount,
                        endpoint: Some(WindowsNfsEndpoint {
                            port: active.server.local_addr().port(),
                            path: active.server.path().to_owned(),
                            letter: None,
                            unc: true,
                            read_only: false,
                        }),
                        unmount_replies: None,
                    }
                } else {
                    WindowsNfsReply {
                        token,
                        mount,
                        endpoint: None,
                        unmount_replies: Some(active.server.unmount_replies()),
                    }
                }
            }
            WindowsNfsStep::Finish(mount)
            | WindowsNfsStep::ClosedUnc(mount)
            | WindowsNfsStep::Detached { mount, .. } => {
                let target = match control.step {
                    WindowsNfsStep::Detached { letter, .. } => Target::Drive(letter),
                    WindowsNfsStep::ClosedUnc(_) => Target::Unc,
                    _ => Target::Direct,
                };
                let active = {
                    let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
                    let binding = bound_mut(&mut entries, token)?;
                    if binding.activity() != Activity::Attaching
                        || !matches!(binding.kernel, Kernel::Attaching)
                        || !binding.pending_nfs.as_ref().is_some_and(|active| {
                            active.mount.owner_id() == mount
                                && active.target == target
                                // A client can already have the root handle.
                                // Only the final drain, outside the registry lock,
                                // checks that its worker actually completed.
                                && (target == Target::Direct || active.server.mount_reply_pending_or_sent())
                        })
                    {
                        return Err(Failure::Rejected(
                            ControlCode::Invalid,
                            "Windows NFS attachment not current",
                        ));
                    }
                    let active = binding.pending_nfs.take().expect("checked under admission");
                    let active = Arc::try_unwrap(active).map_err(|shared| {
                        binding.pending_nfs = Some(shared);
                        Failure::Rejected(ControlCode::Busy, "Windows export in use")
                    })?;
                    WindowsNfs {
                        service: self,
                        token,
                        workspace: binding.workspace.clone(),
                        mount: active.mount,
                        target,
                        server: Some(active.server),
                    }
                };
                active.finish()?;
                WindowsNfsReply {
                    token,
                    mount,
                    unmount_replies: None,
                    endpoint: None,
                }
            }
            WindowsNfsStep::ReadOnly
            | WindowsNfsStep::ReadWrite
            | WindowsNfsStep::Unc { .. }
            | WindowsNfsStep::Discover { .. } => {
                let (target, read_only) = match control.step {
                    WindowsNfsStep::Discover { letter, read_only } => {
                        (Target::Drive(letter), read_only)
                    }
                    WindowsNfsStep::Unc { read_only } => (Target::Unc, read_only),
                    _ => (Target::Direct, control.step == WindowsNfsStep::ReadOnly),
                };
                let access = if read_only {
                    WindowsNfsAccess::ReadOnly
                } else {
                    WindowsNfsAccess::ReadWrite
                };
                let mut active = self.prepare_windows_target(token, access, uid, gid, target)?;
                let endpoint = WindowsNfsEndpoint {
                    port: active.address().port(),
                    letter: target.letter(),
                    unc: target == Target::Unc,
                    path: active.path().to_owned(),
                    read_only,
                };
                let mount = active.mount;
                {
                    let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
                    let binding = bound_mut(&mut entries, token)?;
                    if binding.activity() != Activity::Attaching
                        || !matches!(binding.kernel, Kernel::Attaching)
                        || binding.pending_nfs.is_some()
                    {
                        return Err(Failure::Rejected(
                            ControlCode::Unknown,
                            "Windows NFS admission changed",
                        ));
                    }
                    binding.pending_nfs = Some(Arc::new(Direct {
                        mount,
                        target,
                        server: active.server.take().expect("prepared export"),
                        stale: AtomicBool::new(false),
                    }));
                }
                WindowsNfsReply {
                    token,
                    mount: mount.owner_id(),
                    unmount_replies: None,
                    endpoint: Some(endpoint),
                }
            }
        };
        Ok(Success::reply(Reply::WindowsNfs(reply)))
    }
}

impl Direct {
    // Closing the export's descriptors does not release Windows' cached
    // misses, data and attributes. For a replacement only, let the original
    // UNC client go idle. Then one open of the same private root must obtain
    // a fresh grant. No workspace detach, tree walk or second Commit.
    // The controller owns every client and must quiesce them until the
    // answer. Another client could send UMNT or obtain a grant too.
    fn observe_new_grant(&self, token: WorkspaceToken) -> Result<(), Failure> {
        let server = &self.server;
        let failed = |why| kernel_failure(ControlCode::Failed, "commit:invalidate", why);
        let host = WindowsNfsEndpoint::unc_host(token);
        let share = server
            .path()
            .strip_prefix('/')
            .ok_or_else(|| failed("invalid UNC export"))?;
        let root = || {
            layerfs_os::windows_nfs::private_root(host, share)
                .map_err(|_| failed("Windows could not open the private root after install"))
        };
        // Observe only replies later than the close. Never treat the count
        // as authorization to unmount, discard or delete anything.
        drop(root()?);
        let retired = server.unmount_replies();
        let until = Instant::now() + Duration::from_secs(23);
        let wait = |changed: &dyn Fn() -> bool, reason| {
            layerfs_os::process::wait(until, Duration::from_millis(25), || {
                if changed() {
                    Ok(Some(()))
                } else if !server.serving() {
                    Err(failed(reason))
                } else {
                    Ok(None)
                }
            })?
            .ok_or_else(|| failed(reason))
        };
        wait(
            &|| server.unmount_replies() > retired,
            "Windows client idle not observed after install",
        )?;
        let granted = server.mount_replies();
        let _root = root()?;
        wait(
            &|| server.mount_replies() > granted,
            "no fresh Windows grant after install",
        )?;
        if !server.serving() {
            return Err(failed("Windows export stopped after install"));
        }
        Ok(())
    }

    /// The owner has paused all writers through the answer. A successful
    /// grant is necessary to address the client, never proof of write-out.
    pub(in crate::workspace) fn prepare_commit(
        &self,
        token: WorkspaceToken,
        writers: layerfs_os::windows_nfs::Writers<'_>,
    ) -> Result<(), Failure> {
        const PHASE: &str = "commit:flush";
        let server = &self.server;
        let host = WindowsNfsEndpoint::unc_host(token);
        if !server.mount_replied() || !server.serving() || server.local_addr().ip() != host {
            return Err(kernel_failure(
                ControlCode::Busy,
                PHASE,
                "no live UNC grant",
            ));
        }
        let share = server.path().strip_prefix('/').ok_or(Failure::Rejected(
            ControlCode::Invalid,
            "invalid UNC export",
        ))?;
        layerfs_os::windows_nfs::flush_writers(host, share, writers).map_err(|error| {
            let code = match error.kind() {
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported => {
                    ControlCode::Invalid
                }
                _ if error.raw_os_error() == Some(32) => ControlCode::Busy,
                _ => ControlCode::Failed,
            };
            kernel_failure(
                code,
                PHASE,
                format!(
                    "Windows UNC writer preparation failed ({:?})",
                    error.raw_os_error()
                ),
            )
        })?;
        server
            .close_files()
            .map_err(|failure| kernel_failure(ControlCode::Failed, PHASE, failure.to_string()))?;
        if !server.serving() {
            return Err(kernel_failure(
                ControlCode::Failed,
                PHASE,
                "UNC export stopped",
            ));
        }
        Ok(())
    }
}
