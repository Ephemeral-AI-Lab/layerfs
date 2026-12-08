//! Teardown of an export: terminal unmount and ForceUnmount, and the custody
//! a step that is not established keeps.
//!
//! - Unmount asks the helper to unmount (a busy answer is reversible and the
//!   export keeps serving), then stops the export (every connection joined,
//!   every reference and descriptor given back), revokes the engine mount
//!   and runs the one logical Close. A step that is not established keeps
//!   the export and its engine mount in the entry, as FUSE custody is kept.
//!   A helper that failed or ran out of time is judged by the host's mount
//!   table, never by the mount itself: only a mount Attach saw listed there,
//!   and only an ordinary (not lazy) helper, can be known gone
//!   (`export_helper::listed`, `Helper::lazy`).
//! - ForceUnmount runs the forced helper once, then the same teardown. It is
//!   also how an export kept at Detach for a mount still listed is finished.
//!   A helper that outlives its KILL goes to the retained queue, whose one
//!   background thread polls it (no call waits for it).
use super::{
    super::{kernel::Kernel, registry::bound_mut, Failure, Service, Success},
    custody::{ExportGuard, ExportKept, ExportLeaving, Exported},
    export::{kernel_failure, work, Mounter},
    helper::{Helper, Ran},
};
use layerfs_overlay::CleanupState;
use layerfs_protocol::daemon::{
    AbortDisposition, Activity, ControlCode, DetachDisposition, ForceUnmounted, ForcedCleanup,
    ForcedFacts, ForcedOutcome, MountPhase, MountWork, Reply, TeardownStage, WorkspaceToken,
};
use layerfs_store_service::store::BoundWorkspace;
use std::sync::Arc;

impl Service {
    fn detach_helper(
        &self,
        exported: &Exported,
        pick: fn(&Mounter) -> &Helper,
    ) -> (Option<Helper>, Ran) {
        let helper = self
            .export
            .as_ref()
            .map(|s| pick(&s.config.mounter).clone());
        let port = exported.server.local_addr().port();
        let ran = match &helper {
            Some(h) => {
                self.export
                    .as_ref()
                    .unwrap()
                    .helpers
                    .run(h, port, &exported.ready.directory)
            }
            None => Ran::Failed("export serving not assembled".into()),
        };
        (helper, ran)
    }
    /// Normal terminal unmount of an export-owning entry, admitted by
    /// [`take`] (caller holds [`CustodyGuard`]). A busy client mount is the reversible answer.
    pub(crate) fn unmount_export(
        &self,
        token: WorkspaceToken,
        workspace: Arc<BoundWorkspace>,
        mut export_guard: ExportGuard<'_>,
        prior: Activity,
    ) -> Result<Success, Failure> {
        let (helper, ran) = self.detach_helper(export_guard.exported(), |m| &m.unmount);
        match ran {
            Ran::Done => {}
            Ran::Busy(detail) => {
                let exported = export_guard.disarm();
                self.settle(token, Kernel::Exported(Box::new(exported)), prior);
                return Err(kernel_failure(
                    ControlCode::Busy,
                    "unmount:kernel",
                    format!("client reported the mount busy; no terminal effect: {detail}"),
                ));
            }
            Ran::Failed(_) | Ran::Interrupted(..)
                if self.detached_export(export_guard.exported(), helper.as_ref(), &ran) => {}
            Ran::Failed(detail) | Ran::Interrupted(detail, _) => {
                let exported = export_guard.disarm();
                return Err(self.keep_export(
                    token,
                    TeardownStage::Detach,
                    false,
                    format!("client unmount: {detail}"),
                    exported,
                    None,
                ));
            }
        }
        let exported = export_guard.disarm();
        self.teardown_export(token, &workspace, exported, None)?;
        self.close(token, &workspace, None, None, true)
    }
    /// Whether a failed or timed-out helper proves the client mount is gone:
    /// Attach saw the mount listed (`tracked`), the helper cannot detach
    /// lazily, the helper has ended, and the host's table does not list it
    /// now. A lazy detach (`umount -l`, the Linux force helper) removes the
    /// table entry while the kernel still holds the superblock, so it is
    /// never proof. Neither is a plain Linux `umount` still running: it drops
    /// the table entry before the superblock's shutdown, which flushes the
    /// client's writes through this export ([`Ran::ended`]).
    fn detached_export(&self, exported: &Exported, helper: Option<&Helper>, ran: &Ran) -> bool {
        !helper.is_some_and(Helper::lazy)
            && ran.ended()
            && exported.tracked
            && (self.export.as_ref())
                .is_some_and(|s| matches!(s.is_mounted(&exported.ready.directory), Ok(false)))
    }
    /// After the client mount is gone: stop the export, revoke the engine
    /// mount, remove the directory and leave the entry Unattached for Close.
    fn teardown_export(
        &self,
        token: WorkspaceToken,
        workspace: &BoundWorkspace,
        exported: Exported,
        forced: Option<ForcedFacts>,
    ) -> Result<MountWork, Failure> {
        self.export_phase(token, MountPhase::Draining, Some(work(&exported.server)));
        let Exported {
            server,
            mount,
            ready,
            tracked,
            adopted,
        } = exported;
        let (released, stopped) = match server.try_shutdown() {
            Ok(released) => (released, work(&server)),
            // A call is still served: the export keeps its kernel and the
            // engine mount stays, so nothing is revoked or closed here.
            Err(layerfs_nfs::ShutdownError::Unjoined(unjoined)) => {
                let wait = self
                    .export
                    .as_ref()
                    .map_or(layerfs_nfs::DEFAULT_DRAIN_WAIT, |s| s.config.drain_wait);
                return Err(self.settle_kept(
                    token,
                    ExportKept {
                        stage: TeardownStage::Join,
                        detached: true,
                        detail: format!("export did not drain within {wait:?}: {unjoined:?}"),
                        work: Some(work(&server)),
                        exported: Some(Box::new(Exported {
                            server,
                            mount,
                            ready: ready.clone(),
                            tracked,
                            adopted,
                        })),
                        ready: Some(ready),
                        evidence: Box::new(unjoined),
                        forced,
                    },
                ));
            }
            // All threads exited, then `Kernel::release` panicked: keep custody
            // at Lane and never revoke or close the engine mount.
            Err(layerfs_nfs::ShutdownError::ReleasePanicked) => {
                return Err(self.settle_kept(
                    token,
                    ExportKept {
                        stage: TeardownStage::Lane,
                        detached: true,
                        detail: "export kernel release panicked during teardown".into(),
                        work: Some(work(&server)),
                        exported: Some(Box::new(Exported {
                            server,
                            mount,
                            ready: ready.clone(),
                            tracked,
                            adopted,
                        })),
                        ready: Some(ready),
                        evidence: Box::new(layerfs_nfs::ShutdownError::ReleasePanicked),
                        forced,
                    },
                ));
            }
        };
        if let Err(failure) = self.job(workspace.route(), |client: &crate::OwnerClient, route| {
            client.kernel_revoke(route, mount)
        }) {
            return Err(self.settle_kept(
                token,
                ExportKept {
                    ready: Some(ready),
                    stage: TeardownStage::Revoke,
                    detached: true,
                    detail: failure.wire().detail,
                    work: None,
                    exported: None,
                    evidence: Box::new((failure, mount, released)),
                    forced,
                },
            ));
        }
        if !adopted {
            drop(std::fs::remove_dir(&ready.directory));
        }
        if let Some(serving) = self.export.as_ref() {
            drop(std::fs::remove_dir(serving.spill_root()));
        }
        if let Ok(mut entries) = self.entries.lock() {
            if let Ok(binding) = bound_mut(&mut entries, token) {
                binding.kernel = Kernel::Unattached;
                binding.target = None;
            }
        }
        self.released
            .lock()
            .map(|mut last| *last = Some((token, released)))
            .ok();
        Ok(stopped)
    }
    fn export_phase(&self, token: WorkspaceToken, phase: MountPhase, work: Option<MountWork>) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Ok(binding) = bound_mut(&mut entries, token) {
                if let Kernel::ExportLeaving(leaving) = &mut binding.kernel {
                    leaving.phase = phase;
                    if let Some(work) = work {
                        leaving.work = work;
                    }
                }
            }
        }
    }
    /// Describes retained export custody for an operator. Observation only.
    pub fn retained_export(&self, token: WorkspaceToken) -> Result<Option<String>, Failure> {
        if let Some(serving) = &self.export {
            serving.helpers.reap();
        }
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        Ok(match &bound_mut(&mut entries, token)?.kernel {
            Kernel::ExportKept(kept) => Some(format!("{kept:?}")),
            _ => None,
        })
    }
    /// Forced terminal unmount of an export-owning entry: the same
    /// before-effect guard as FUSE, one forced client unmount, then the
    /// normal teardown and Close.
    pub(crate) fn force_export(
        &self,
        token: WorkspaceToken,
        relinquish_unknown: bool,
    ) -> Result<Success, Failure> {
        if let Some(workspace) = self.admit_unattached(token)? {
            return self.guard_custody(token, || self.close(token, &workspace, None, None, false));
        }
        let (workspace, exported, commit, prior) = {
            let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = bound_mut(&mut entries, token)?;
            // Read before `take` drops the retained custody: a restartable
            // prior's Commit custody and fence must reach this attempt's
            // receipt, and `take` consumes the only copy (#538).
            let (commit, prior) =
                super::super::teardown::forced::guard(value, token, relinquish_unknown)?;
            let exported = take(&mut value.kernel, MountPhase::Stopping)?;
            value.enter(Activity::Closing);
            value.epoch = value.epoch.saturating_add(1);
            (value.workspace.clone(), exported, commit, prior)
        };
        self.guard_custody(token, || {
            let mut facts = ForcedFacts {
                abort: AbortDisposition::Written,
                detach: DetachDisposition::NotAttempted,
                commit: prior.as_ref().map_or(commit, |facts| facts.commit.clone()),
                fenced: prior.as_ref().map_or(0, |facts| facts.fenced),
            };
            let panic_facts = ForcedFacts {
                detach: DetachDisposition::Failed,
                ..facts.clone()
            };
            let mut export_guard = ExportGuard::new(self, token, exported, Some(panic_facts));
            let (helper, ran) = self.detach_helper(export_guard.exported(), |m| &m.force);
            match ran {
                Ran::Done => {}
                Ran::Busy(_) | Ran::Failed(_) | Ran::Interrupted(..)
                    if self.detached_export(export_guard.exported(), helper.as_ref(), &ran) => {}
                other => {
                    let (detach, detail) = match other {
                        Ran::Busy(detail) => (DetachDisposition::Busy, detail),
                        Ran::Failed(detail) | Ran::Interrupted(detail, _) => {
                            (DetachDisposition::Failed, detail)
                        }
                        Ran::Done => unreachable!(),
                    };
                    facts.detach = detach;
                    let exported = export_guard.disarm();
                    return Err(self.keep_export(
                        token,
                        TeardownStage::Detach,
                        false,
                        format!("forced client unmount: {detail}"),
                        exported,
                        Some(facts),
                    ));
                }
            }
            facts.detach = DetachDisposition::Detached;
            let exported = export_guard.disarm();
            let work = self.teardown_export(token, &workspace, exported, Some(facts.clone()))?;
            let kernel = self.closed(token, &workspace, None, Some(facts.clone()), true)?;
            let (cleanup, observation_failure) = match self
                .owner
                .observe_cleanup(None, token.namespace, token.workspace.to_bytes())
                .map_err(Failure::Owner)
            {
                Ok(CleanupState::Held) => (ForcedCleanup::Held, None),
                Ok(CleanupState::Queued) => (ForcedCleanup::Queued, None),
                Ok(CleanupState::Gone) => (ForcedCleanup::Gone, None),
                Ok(CleanupState::Live) => (
                    ForcedCleanup::Unobserved,
                    Some(Box::new(Failure::Rejected(
                        ControlCode::Unknown,
                        "closed Workspace remains live",
                    ))),
                ),
                Err(error) => (ForcedCleanup::Unobserved, Some(Box::new(error))),
            };
            self.depart(
                token,
                Success {
                    reply: Reply::ForceUnmounted(Box::new(ForceUnmounted {
                        token,
                        outcome: ForcedOutcome {
                            facts,
                            work,
                            cleanup,
                        },
                    })),
                    commit: None,
                    observation_failure,
                    kernel,
                },
                true,
            )
        })
    }
}

/// Terminal admission over an export-owning entry; the entry observes the
/// export as leaving until the operation settles it.
pub(crate) fn take(kernel: &mut Kernel, phase: MountPhase) -> Result<Exported, Failure> {
    let exported = match kernel {
        Kernel::Exported(_) => match std::mem::replace(kernel, Kernel::Unattached) {
            Kernel::Exported(exported) => *exported,
            _ => unreachable!("checked export"),
        },
        Kernel::ExportKept(kept)
            if phase == MountPhase::Stopping && (kept.forceable() || kept.restartable()) =>
        {
            match std::mem::replace(kernel, Kernel::Unattached) {
                Kernel::ExportKept(mut kept) => *kept.exported.take().expect("retained export"),
                _ => unreachable!("checked retained export"),
            }
        }
        Kernel::ExportLeaving(_) => {
            return Err(kernel_failure(
                ControlCode::Busy,
                "unmount:admission",
                "terminal unmount already admitted",
            ))
        }
        _ => {
            return Err(kernel_failure(
                ControlCode::Invalid,
                "unmount:admission",
                "Workspace owns no export",
            ))
        }
    };
    *kernel = Kernel::ExportLeaving(Box::new(ExportLeaving {
        ready: exported.ready.clone(),
        phase,
        work: work(&exported.server),
    }));
    Ok(exported)
}
