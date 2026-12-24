//! One kernel Attach: engine mount owner, the mount's request owner, then a serving session.
use super::{
    super::{
        kernel::{Kernel, MountPoint},
        receipts::KernelFailure,
        registry::{attachable, bound_mut, CustodyGuard},
        Failure, Service, Success,
    },
    dispatcher::{ready, stage, Attached, Evidence, Kept, KernelServing},
};
use layerfs_fuse::{
    attributes::Identity,
    mount::Mounting,
    session::{AttachPhase, AttachRemainder, KernelSession, SessionConfig},
    DispatchError,
};
use layerfs_overlay::KernelMount;
use layerfs_protocol::daemon::{
    Activity, ControlCode, Reply, TeardownStage, WorkspaceToken, MOUNT_DIRECTORY_LIMIT,
};
use layerfs_store_service::store::BoundWorkspace;
use std::sync::Arc;

/// Where a failed Attach leaves the entry.
enum Stop {
    /// No engine, request, kernel or directory owner of this attempt remains.
    Unattached(Failure),
    /// The engine mount outcome is unknown: never a second attachment.
    Unknown(Failure),
    /// A connection or engine owner could not be disposed and is kept.
    Retained(Box<Kept>),
}
impl Service {
    /// Ready is acknowledged only after the kernel mount exists, the handshake
    /// completed, every receive loop entered and the registry records it.
    /// `name` names its mount home folder (#846); `None` keeps the
    /// namespace number. `target` replaces the mount home's folder with an
    /// adopted empty directory ([`MountPoint`]). `allow_other` (#1207) is
    /// refused before any effect where [`Self::allow_other_refusal`] says.
    pub(crate) fn attach(
        &self,
        token: WorkspaceToken,
        name: Option<&str>,
        (writeback, allow_other, io_uring): (bool, bool, bool),
        target: Option<&str>,
        timing: &layerfs_telemetry::timer::TimingScope<'_, layerfs_telemetry::timer::Active>,
    ) -> Result<Success, Failure> {
        if allow_other {
            if let Some(message) = self.allow_other_refusal() {
                return self.refuse_attach(token, "attach:allow-other", &message);
            }
        }
        if let Some(export) = self.export.clone() {
            if io_uring {
                return self.refuse_attach(
                    token,
                    "attach:io-uring",
                    "FUSE-over-io_uring is unavailable on the NFS route; mount without --io-uring",
                );
            }
            if writeback {
                return self.refuse_writeback(
                    token,
                    "the kernel writeback cache is a FUSE mount profile; the NFS route has none",
                );
            }
            return crate::telemetry::phase(timing, "kernel.attach", || {
                self.attach_export(&export, token, (name, target))
            });
        }
        let Some(serving) = self.kernel.clone() else {
            if io_uring {
                return self.refuse_attach(
                    token,
                    "attach:io-uring",
                    "FUSE-over-io_uring requires FUSE kernel serving, which this daemon has not assembled",
                );
            }
            if writeback {
                return self.refuse_writeback(
                    token,
                    "the kernel writeback cache requires FUSE kernel serving, which this daemon has not assembled",
                );
            }
            return Err(Failure::Rejected(
                ControlCode::Invalid,
                "kernel serving not assembled",
            ));
        };
        let workspace = self.admit_attach(token, writeback)?;
        let mut custody = CustodyGuard::arm(self, token);
        #[cfg(feature = "daemon-fault")]
        crate::workspace::fault::hit(crate::workspace::fault::FaultPoint::AttachMount);
        let outcome = match crate::telemetry::phase(timing, "kernel.attach", || {
            self.attach_admitted(
                &serving,
                (token, name, target),
                &workspace,
                (writeback, allow_other, io_uring),
            )
        }) {
            Ok(attached) => {
                let reply = Reply::Ready(Box::new(attached.ready.clone()));
                self.settle(token, Kernel::Ready(Box::new(attached)), Activity::Idle);
                Ok(Success::reply(reply))
            }
            Err(Stop::Unattached(failure)) => {
                self.settle(token, Kernel::Unattached, Activity::Idle);
                // A kernel that does not offer the writeback cache: nothing
                // of this attempt remains, and there is no fallback.
                if matches!(&failure, Failure::Kernel(kernel) if kernel.phase == "attach:writeback")
                {
                    let outcome = self.refuse_writeback(
                        token,
                        "the kernel does not offer the FUSE writeback cache",
                    );
                    custody.disarm();
                    return outcome;
                }
                if matches!(&failure, Failure::Kernel(kernel) if kernel.phase == "attach:io-uring")
                {
                    let outcome = self.refuse_attach(
                        token,
                        "attach:io-uring",
                        "the kernel does not offer FUSE-over-io_uring; mount without --io-uring",
                    );
                    custody.disarm();
                    return outcome;
                }
                Err(failure)
            }
            Err(Stop::Unknown(failure)) => {
                self.settle(token, Kernel::Attaching, Activity::Uncertain);
                Err(failure)
            }
            Err(Stop::Retained(kept)) => {
                let custody_reply = kept.custody(token);
                self.settle(token, Kernel::Retained(kept), Activity::Uncertain);
                Err(Failure::Retained(Box::new(custody_reply)))
            }
        };
        custody.disarm();
        outcome
    }
    fn admit_attach(
        &self,
        token: WorkspaceToken,
        writeback: bool,
    ) -> Result<Arc<BoundWorkspace>, Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        attachable(token, value)?;
        value.kernel = Kernel::Attaching;
        value.writeback = writeback;
        value.enter(Activity::Attaching);
        value.epoch = value.epoch.saturating_add(1);
        Ok(value.workspace.clone())
    }
    /// Why this daemon cannot mount with `allow_other` (#1207), read before
    /// any effect: only the `fuse-user` route takes it (a direct mount has
    /// it already; the NFS route has no FUSE mount), and `fusermount3`
    /// refuses it unless `/etc/fuse.conf` holds `user_allow_other`. `None`
    /// when it can. One read of the file; nothing is retried.
    fn allow_other_refusal(&self) -> Option<String> {
        let user =
            (self.kernel.as_ref()).is_some_and(|serving| serving.config.mounting == Mounting::User);
        if self.export.is_some() || !user {
            return Some(Self::ALLOW_OTHER_OFF_ROUTE.to_owned());
        }
        allow_other_configured()
    }
    fn attach_admitted(
        &self,
        serving: &KernelServing,
        (token, name, target): (WorkspaceToken, Option<&str>, Option<&str>),
        workspace: &Arc<BoundWorkspace>,
        (writeback, allow_other, io_uring): (bool, bool, bool),
    ) -> Result<Attached, Stop> {
        let point =
            MountPoint::select(&serving.config.mounts, &self.targets, (token, name, target))
                .map_err(Stop::Unattached)?;
        self.hold_target(token, point.reserved)
            .map_err(Stop::Unattached)?;
        let Some(text) = point
            .path
            .to_str()
            .filter(|text| text.len() <= MOUNT_DIRECTORY_LIMIT)
            .map(str::to_owned)
        else {
            return Err(Stop::Unattached(Failure::kernel(
                ControlCode::Invalid,
                "attach:directory",
                "mount directory exceeds the control record bound",
            )));
        };
        let root = workspace
            .operation()
            .and_then(|operation| operation.workspace().base())
            .map(|base| base.root().root_inode().serial())
            .map_err(|error| Stop::Unattached(Failure::Workspace(error)))?;
        let unknown = |failure: Failure| {
            if failure.uncertain() {
                Stop::Unknown(failure)
            } else {
                Stop::Unattached(failure)
            }
        };
        // Prepare the initial authoritative range before any kernel request
        // can create an inode. Bind stays a read-only snapshot operation.
        let operation = workspace
            .operation()
            .map_err(|error| Stop::Unattached(Failure::Workspace(error)))?;
        if let Err(error) = operation.workspace().prepare_serials(operation.ports()) {
            let failure = match operation.ports().failure() {
                Ok(Some(cause)) => match cause.as_ref() {
                    crate::store::PortError::History(error) => Failure::History(error.clone()),
                    _ => Failure::Workspace(error),
                },
                Ok(None) | Err(_) => Failure::Workspace(error),
            };
            return Err(unknown(failure));
        }
        drop(operation);
        let mount = self
            .job(
                workspace.route(),
                |job_client: &crate::OwnerClient, job_route| {
                    job_client.kernel_mount_named(job_route, root, writeback)
                },
            )
            .map_err(unknown)?;
        let failed = |code, phase, detail: String| KernelFailure {
            code,
            phase,
            detail,
            evidence: None,
        };
        let queue = match serving.register(mount) {
            Ok(queue) => queue,
            Err(error) => {
                let code = if error == DispatchError::Capacity {
                    ControlCode::Capacity
                } else {
                    ControlCode::Failed
                };
                let failure = failed(code, "attach:mount", format!("mount lane: {error:?}"));
                return Err(self.unwind(workspace, mount, failure));
            }
        };
        let config = &serving.config;
        let attached = KernelSession::attach(
            SessionConfig {
                directory: point.path,
                adopted: point.adopted,
                mounting: config.mounting,
                owner_uid: config.owner_uid,
                owner_gid: config.owner_gid,
                ready_wait: config.ready_wait,
                drain_wait: config.drain_wait,
                control: config.control.clone(),
                writeback,
                io_uring,
                allow_other,
            },
            queue,
            Arc::new(crate::Mounted(workspace.clone())),
            Identity {
                root,
                uid: config.command_uid,
                gid: config.command_gid,
            },
        );
        let failure = match attached {
            Ok(session) => {
                return match ready(token, text, &session) {
                    Some(ready) => Ok(Attached { session, ready }),
                    // A serving session always recorded both receipts; keep the
                    // owner rather than guess if that invariant is ever broken.
                    None => Err(Stop::Retained(Box::new(Kept {
                        ready: None,
                        stage: TeardownStage::Detach,
                        detail: "serving session without negotiation receipt".into(),
                        observer: Some(session.observer()),
                        evidence: Evidence::Other(Box::new(session)),
                        forced: None,
                    }))),
                };
            }
            Err(failure) => failure,
        };
        let detail = failure.to_string();
        let kept = match &failure.remainder {
            AttachRemainder::Retained(undrained) => {
                Some((stage(undrained.stage), Some(undrained.session.observer())))
            }
            AttachRemainder::Unmounted { lane: Some(_), .. } => Some((TeardownStage::Lane, None)),
            // A mount the helper may have left: kept, never guessed gone.
            AttachRemainder::Helper { .. } => Some((TeardownStage::Detach, None)),
            AttachRemainder::Unmounted { lane: None, .. } | AttachRemainder::Disposed(_) => None,
        };
        if let Some((stage, observer)) = kept {
            return Err(Stop::Retained(Box::new(Kept {
                ready: None,
                stage,
                detail,
                observer,
                evidence: Evidence::Other(Box::new((failure, mount))),
                forced: None,
            })));
        }
        let phase = if writeback && layerfs_fuse::mount::writeback_absent(&failure.cause) {
            "attach:writeback"
        } else if io_uring
            && matches!(failure.phase, AttachPhase::Handshake | AttachPhase::Serving)
            && layerfs_fuse::mount::io_uring_absent(&failure.cause)
        {
            "attach:io-uring"
        } else if failure.mounted {
            "attach:session"
        } else {
            "attach:mount"
        };
        let mut refusal = failed(ControlCode::Failed, phase, detail);
        refusal.evidence = Some(failure);
        Err(self.unwind(workspace, mount, refusal))
    }
    /// No connection or request owner of this attempt remains: release its engine owner
    /// so the entry returns to Unattached. An unacknowledged release is kept.
    fn unwind(
        &self,
        workspace: &BoundWorkspace,
        mount: KernelMount,
        failure: KernelFailure,
    ) -> Stop {
        match self.job(
            workspace.route(),
            |job_client: &crate::OwnerClient, job_route| job_client.kernel_revoke(job_route, mount),
        ) {
            Ok(()) => Stop::Unattached(Failure::Kernel(Box::new(failure))),
            other => Stop::Retained(Box::new(Kept {
                ready: None,
                stage: TeardownStage::Revoke,
                detail: failure.detail.clone(),
                observer: None,
                evidence: Evidence::Other(Box::new((failure, mount, other))),
                forced: None,
            })),
        }
    }
}

/// Why this host's `/etc/fuse.conf` keeps `fusermount3` from mounting with
/// `allow_other` for this ordinary user (#1207), naming the line an
/// administrator adds; `None` when it holds `user_allow_other`.
fn allow_other_configured() -> Option<String> {
    use layerfs_os::share::{allows_other_here, ADD_USER_ALLOW_OTHER, FUSE_CONF, USER_ALLOW_OTHER};
    match allows_other_here() {
        Ok(true) => None,
        Ok(false) => Some(format!(
            "{FUSE_CONF} does not hold `{USER_ALLOW_OTHER}`, without which fusermount3 refuses \
             allow_other to an ordinary user: an administrator adds that line on its own \
             (`{ADD_USER_ALLOW_OTHER}`), then mount again"
        )),
        Err(error) => Some(format!(
            "{FUSE_CONF} cannot be read ({error}), so whether it allows allow_other is not \
             known: mount without --allow-other, or make it readable"
        )),
    }
}
