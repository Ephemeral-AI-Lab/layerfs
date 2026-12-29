//! One exact local failure disposition, never a guessed history cleanup.
use crate::store::{BoundWorkspace, CommitFailure};
use crate::OwnerError;
use layerfs_content::ObjectId;

impl BoundWorkspace {
    /// One original job of the Commit thread. Admission is a readiness wait
    /// before the single attempt, as for a filesystem request: a Workspace
    /// busy with other callers delays the Commit and does not refuse it.
    pub(super) fn job<T>(
        &self,
        command: impl FnOnce(&crate::OwnerClient, layerfs_vfs::Route) -> Result<T, crate::OwnerError>
            + Send,
    ) -> Result<T, OwnerError> {
        command(&self.owner, self.route())
    }
    /// Fold definite nonpublication, or a confirmed writeback publication
    /// whose install definitely failed before changing the local view. In
    /// the latter case the capture's candidate is already in history: only
    /// the later edits may participate in the next merge. Keep the old
    /// local root and every marker verdict. Never infer a publication from
    /// a later lookup or repeat an install.
    pub(super) fn settle_failure(
        &self,
        mut failure: CommitFailure,
        fold: Option<(ObjectId, ObjectId)>,
    ) -> Box<CommitFailure> {
        // A revoked binding has no next local view to preserve.
        if failure.uncertain() || self.owner.retired() {
            return Box::new(failure);
        }
        if failure.published.is_some() {
            let Some((local_root, ours)) = fold else {
                return Box::new(failure);
            };
            let Ok(mut pending) = self.pending.lock() else {
                return Box::new(failure);
            };
            let merge = pending.get_or_insert_with(|| super::merge::PendingMerge {
                local_root,
                conflicted: Vec::new(),
                marked: Default::default(),
                verdicts: Vec::new(),
                merge_base: None,
            });
            merge.merge_base = Some(ours);
        }
        let Some(capture) = failure.capture else {
            failure.locally_settled = true;
            return Box::new(failure);
        };
        match self.job(|job_client: &crate::OwnerClient, job_route| {
            job_client.resolve_failed(job_route, capture)
        }) {
            Ok(()) => failure.locally_settled = true,
            Err(error) => failure.local_error = Some(error),
        }
        Box::new(failure)
    }
}
