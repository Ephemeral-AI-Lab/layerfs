//! The one resolution of a Workspace's retained Commit custody, run when its
//! next Commit is requested (store-service `store/resolve.rs`). It is not a
//! retry: nothing is resent. A record whose publication outcome the attempt
//! could not determine stays for the next request, which only reads again.
use super::super::{
    registry::{bound_mut, Binding, CustodyGuard},
    Failure, Service,
};
use crate::store::Resolution;
use layerfs_protocol::daemon::{Activity, ControlCode, ControlRefusal, WorkspaceToken};

impl Service {
    /// When `token`'s Workspace is `Uncertain` or `LocalFailure` with a
    /// retained Commit record, takes the entry for the attempt (activity
    /// `Committing`, phase `resolve`), runs it once and settles the entry:
    /// resolved, it is `Idle` and the Commit's own admission follows;
    /// unresolved, it keeps custody (`LocalFailure` once a publication is
    /// known) and the Commit is refused `Unknown` with the reason, or, for a
    /// writeback install that waits only for kernel references, with the
    /// Commit's `LiveConflict`. Any other entry is left to that admission.
    /// Before a normal unmount of a writeback mount: a Commit published and
    /// not installed (its kernel referenced a merged file after the held
    /// check) gets its one resolution too, so the unmount is not refused
    /// for a publication that only waits for its install. Installed, or
    /// folded back for a merge, the unmount's drain and dirty check follow.
    /// Any other custody is left to the unmount's own admission.
    pub(crate) fn resolve_published(&self, token: WorkspaceToken) -> Result<(), Failure> {
        {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = super::super::registry::bound(&entries, token)?;
            if !value.writeback
                || value.activity != Activity::LocalFailure
                || value.published.is_none()
            {
                return Ok(());
            }
        }
        self.resolve_custody(token)
    }
    /// Before a resolution on a writeback mount: the kernel's dirty pages
    /// are written out first (the drain's own rules: no lock, no owner job
    /// held, the control thread), so bytes a late descriptor wrote are rows
    /// the resolution sees, and its answer does not depend on whether a
    /// status drained before. Nothing without retained custody to resolve.
    /// A file the drain cannot reach is refused here, at `phase`; the
    /// serials whose `fsync` failed are returned, already in the write-out
    /// record: a Commit goes on (the resolution publishes nothing, and the
    /// Commit's own drain refuses for them), an unmount refuses.
    pub(crate) fn drain_for_resolution(
        &self,
        token: WorkspaceToken,
        phase: &'static str,
    ) -> Result<Vec<u64>, Failure> {
        {
            let entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = super::super::registry::bound(&entries, token)?;
            if !value.writeback
                || !matches!(value.activity, Activity::Uncertain | Activity::LocalFailure)
                || !value.workspace.has_retained()
            {
                return Ok(Vec::new());
            }
        }
        self.drain_files(token, phase)
            .map(|drained| drained.unflushed)
    }
    pub(super) fn resolve_custody(&self, token: WorkspaceToken) -> Result<(), Failure> {
        self.resolve_checked(token, |_binding| {
            #[cfg(windows)]
            if _binding.pending_nfs.is_some() {
                // Preserve retained knowledge instead of turning it into Busy.
                super::super::registry::idle(_binding)?;
                return Err(Failure::Rejected(
                    ControlCode::Busy,
                    "Windows NFS export still active",
                ));
            }
            Ok(())
        })
    }

    // An old receipt must not settle retained custody for a later export.
    // Check the attachment in the same critical section as taking custody.
    pub(super) fn resolve_checked(
        &self,
        token: WorkspaceToken,
        check: impl FnOnce(&Binding) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let (workspace, before) = {
            let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
            let value = bound_mut(&mut entries, token)?;
            check(value)?;
            let before = value.activity;
            if !matches!(before, Activity::Uncertain | Activity::LocalFailure)
                || !value.workspace.has_retained()
            {
                return Ok(());
            }
            value.enter(Activity::Committing);
            value.phase = "resolve";
            value.epoch = value.epoch.saturating_add(1);
            (value.workspace.clone(), before)
        };
        let mut custody = CustodyGuard::arm(self, token);
        let notifier = self.entry_notifier(token, true);
        let result = workspace.with_entry_notifier(notifier, || workspace.resolve_retained());
        // An install of a merged root replaced what the Workspace showed.
        let invalidated = match &result {
            Ok(Some(Resolution {
                replaced: Some((shown, installed)),
                ..
            })) => self.invalidate(token, &workspace, *shown, *installed),
            _ => Ok(()),
        };
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let value = bound_mut(&mut entries, token)?;
        value.epoch = value.epoch.saturating_add(1);
        match result {
            Ok(Some(_resolved)) => {
                value.snapshot = workspace.snapshot().map_err(Failure::Workspace)?;
                value.published = None;
                value.enter(value.after_commit());
                custody.disarm();
                // A new Windows request can be refused while reconciling
                // the previous Commit. Preserve which operation published.
                #[cfg(windows)]
                if value.pending_nfs.is_some() {
                    return invalidated.map_err(|cause| {
                        let mut previous = cause.wire();
                        previous.phase = "resolve".into();
                        previous.published = _resolved.outcome;
                        Failure::Custody(Box::new(previous))
                    });
                }
                invalidated
            }
            Ok(None) => {
                value.enter(before);
                custody.disarm();
                Ok(())
            }
            Err(unresolved) => {
                let unresolved = *unresolved;
                if unresolved.published.is_some() {
                    value.published = unresolved.published;
                }
                value.enter(if value.published.is_some() {
                    Activity::LocalFailure
                } else {
                    before
                });
                custody.disarm();
                // A writeback install that only waits for the kernel to
                // release a merged file answers as that Commit's own
                // `LiveConflict` (`Busy`), its publication known.
                if let Some(waiting) = unresolved.waiting {
                    return Err(Failure::Commit(waiting));
                }
                Err(Failure::Custody(Box::new(ControlRefusal {
                    code: ControlCode::Unknown,
                    phase: "admission".into(),
                    moved: None,
                    published: value.published.clone(),
                    detail: super::super::kernel::bounded(&format!(
                        "original Commit custody retained; its one resolution did not settle it: {}",
                        unresolved.reason
                    )),
                })))
            }
        }
    }
}
