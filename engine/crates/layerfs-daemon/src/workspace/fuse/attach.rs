//! One kernel Attach: engine mount owner, the mount's request owner, then a serving session.
use super::{
    super::{
        kernel::Kernel, receipts::KernelFailure, route::attach::Stop, Failure, Service, Success,
    },
    dispatcher::{ready, Attached, KernelServing},
};
use layerfs_fuse::{
    attributes::Identity,
    mount::Mounting,
    session::{AttachPhase, KernelSession, SessionConfig},
    MountRequests,
};
use layerfs_protocol::daemon::{CommitKnowledge, ControlCode, ReadyMount, Reply, WorkspaceToken};
use layerfs_store_service::store::BoundWorkspace;
use std::sync::Arc;

impl Service {
    /// Ready is acknowledged only after the kernel mount exists, the handshake
    /// completed, all loops entered, the abort control bound and the registry recorded it.
    /// `name` names its mount home folder (#846); `None` keeps the
    /// namespace number. `target` replaces the mount home's folder with an
    /// adopted empty directory. `allow_other` (#1207) is
    /// refused before any effect where [`Self::allow_other_refusal`] says.
    /// Checks mount options that this daemon cannot serve before binding.
    pub(crate) fn precheck_mount_options(
        &self,
        options: &layerfs_protocol::daemon::MountOptions,
    ) -> Option<Reply> {
        if options.allow_other {
            if let Some(message) = self.allow_other_refusal() {
                return Some(Self::unsupported_mount(
                    "attach:allow-other",
                    &message,
                    true,
                ));
            }
        }
        if options.writeback {
            if self.export.is_some() {
                return Some(Self::unsupported_mount(
                    "attach:writeback",
                    "the kernel writeback cache is a FUSE mount profile; the NFS route has none",
                    true,
                ));
            }
            if self.kernel.is_none() {
                return Some(Self::unsupported_mount(
                    "attach:writeback",
                    "the kernel writeback cache requires FUSE kernel serving, which this daemon has not assembled",
                    true,
                ));
            }
        }
        None
    }

    pub(crate) fn attach(
        &self,
        token: WorkspaceToken,
        binding: layerfs_history::BranchSnapshot,
        name: Option<&str>,
        (writeback, allow_other): (bool, bool),
        target: Option<&str>,
        timing: &layerfs_telemetry::timer::TimingScope<'_, layerfs_telemetry::timer::Active>,
    ) -> Result<Success, Failure> {
        if allow_other {
            if let Some(message) = self.allow_other_refusal() {
                return self.refuse_attach(token, "attach:allow-other", &message);
            }
        }
        if let Some(export) = &self.export {
            if writeback {
                return self.refuse_writeback(
                    token,
                    "the kernel writeback cache is a FUSE mount profile; the NFS route has none",
                );
            }
            return crate::telemetry::phase(timing, "kernel.attach", || {
                self.attach_export(export, token, binding, (name, target))
            });
        }
        let Some(serving) = &self.kernel else {
            return Ok(Success::reply(Reply::Mounted {
                token,
                binding,
                ready: None,
            }));
        };
        self.attach_kernel(token, binding, writeback, |workspace| {
            crate::telemetry::phase(timing, "kernel.attach", || {
                self.attach_admitted(
                    serving,
                    (token, name, target),
                    workspace,
                    (writeback, allow_other),
                )
            })
        })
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
        (writeback, allow_other): (bool, bool),
    ) -> Result<(Kernel, ReadyMount), Stop> {
        let config = &serving.config;
        let (point, mount) =
            self.prepare_mount(workspace, &config.mounts, (token, name, target), writeback)?;
        let attached = KernelSession::attach(
            SessionConfig {
                directory: point.directory.clone().into(),
                adopted: point.adopted,
                mounting: config.mounting,
                owner_uid: config.owner_uid,
                owner_gid: config.owner_gid,
                ready_wait: config.ready_wait,
                drain_wait: config.drain_wait,
                control: config.control.clone(),
                writeback,
                allow_other,
            },
            MountRequests::new(mount),
            Arc::new(crate::Mounted(workspace.clone())),
            Identity {
                root: mount.root_serial(),
                uid: config.command_uid,
                gid: config.command_gid,
            },
        );
        let mut failure = match attached {
            Ok(session) => {
                #[cfg(feature = "daemon-fault")]
                if super::super::fault::take(super::super::fault::FaultPoint::AttachStillMounted) {
                    return Err(Stop::Mounted(Box::new(session), "injected refusal".into()));
                }
                if let Some(receipt) = ready(token, point.directory, &session, config.mounting) {
                    let attached = Attached::new(session, Some(receipt.clone()));
                    return Ok((Kernel::Ready(Box::new(attached)), receipt));
                }
                session.abandon(
                    layerfs_fuse::session::AttachPhase::Receipt,
                    std::io::Error::other("serving session without negotiation receipt"),
                )
            }
            Err(failure) => failure,
        };
        let detail = failure.to_string();
        if let Some(Err(still)) = failure.teardown {
            let detail = format!("{detail}; {still}");
            return Err(Stop::Mounted(Box::new(still.session), detail));
        }
        if let Some(Ok(drained)) = &mut failure.teardown {
            if let Some(pending) = drained.pending.take() {
                self.defer_drain(token)
                    .map_err(|failure| Stop::Broken(Kernel::Unattached, failure))?;
                let workspace = workspace.clone();
                let commit = CommitKnowledge::Absent;
                let held = Success::reply(Reply::UnmountPending(token, commit.clone()));
                self.after_detach(token, false, held, move |service| {
                    pending.finish();
                    service.revoke_kernel(&workspace, mount)?;
                    service.closed(token, &workspace, None, true, &commit)?;
                    service.depart(token, Success::reply(Reply::Unmounted(token, commit)), true)
                })
                .map_err(Stop::Retiring)?;
                return Err(Stop::Retiring(Failure::kernel(
                    ControlCode::Unknown,
                    "attach:draining",
                    detail,
                )));
            }
        }
        if failure.helper_unsettled || failure.lane_error.is_some() {
            return Err(Stop::Broken(
                Kernel::Unattached,
                Failure::kernel(ControlCode::Failed, "attach:mount", detail),
            ));
        }
        let phase = if writeback && layerfs_fuse::mount::writeback_absent(&failure.cause) {
            "attach:writeback"
        } else if failure.phase == AttachPhase::Abort {
            "attach:abort"
        } else if failure.teardown.is_some() {
            "attach:session"
        } else {
            "attach:mount"
        };
        let refusal = Failure::Kernel(Box::new(KernelFailure {
            code: ControlCode::Failed,
            phase,
            detail,
            evidence: Some(failure),
        }));
        // Release the engine mount only after the kernel and request owners
        // are gone. An unacknowledged release must keep the reservation.
        Err(match self.revoke_kernel(workspace, mount) {
            Ok(()) => Stop::Unattached(refusal),
            Err(_) => Stop::Broken(Kernel::Unattached, refusal),
        })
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
