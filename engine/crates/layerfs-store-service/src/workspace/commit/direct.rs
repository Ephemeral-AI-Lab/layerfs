//! Direct Workspace Commit construction: runs one caller-supplied producer on
//! the Commit construction thread through the same bounded `pipeline` queue,
//! `Staging` cache, fused publication, merge, validation and install path as
//! `commit_captured`, without staging file payloads through the overlay.
use super::{
    captured::{Candidate, Staging},
    pipeline::Piped,
};
use crate::store::{BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitSuccess};
use layerfs_content::{
    filesystem::FilesystemRootId, AuthenticatedObjects, ConstructionCapacities, ConstructionPolicy,
    ContentError, FinalizedConsumer,
};
use layerfs_history::{BranchSnapshot, CommitVia};
use layerfs_overlay::Capture;
use layerfs_vfs::{ConstructedObjects, FileDigests};
use std::{cell::RefCell, sync::Arc};

/// Authoritative Store ports and policy passed to a direct Commit producer
/// running on the single Commit construction thread.
pub struct DirectConstruct<'a> {
    pub objects: &'a dyn AuthenticatedObjects,
    pub digests: &'a dyn FileDigests,
    pub policy: ConstructionPolicy,
    pub capacities: &'a ConstructionCapacities,
    pub snapshot: &'a BranchSnapshot,
    pub capture: Capture,
}

impl BoundWorkspace {
    /// Commits changes constructed directly by `produce` on the single Commit
    /// construction thread, sharing the exact same Save, bounded pipeline,
    /// fused publication, 3-way merge, conflict handling, validation and
    /// install path as [`Self::commit_captured`].
    ///
    /// When `has_external_changes` is false and the overlay is clean over an
    /// unmoved head, returns `UpToDate` without starting a Save or capture.
    pub fn commit_direct<F>(
        &self,
        options: &CommitOptions,
        has_external_changes: bool,
        produce: F,
    ) -> Result<CommitSuccess, Box<CommitFailure>>
    where
        F: FnOnce(
                &DirectConstruct<'_>,
                &mut dyn FinalizedConsumer,
            ) -> Result<FilesystemRootId, CommitError>
            + Send,
    {
        layerfs_persistence::one_call(|| {
            self.commit_direct_once(options, has_external_changes, produce)
        })
    }

    fn commit_direct_once<F>(
        &self,
        options: &CommitOptions,
        has_external_changes: bool,
        produce: F,
    ) -> Result<CommitSuccess, Box<CommitFailure>>
    where
        F: FnOnce(
                &DirectConstruct<'_>,
                &mut dyn FinalizedConsumer,
            ) -> Result<FilesystemRootId, CommitError>
            + Send,
    {
        let mut admission = self.admit_commit()?;
        let constructed: RefCell<Option<Arc<ConstructedObjects>>> = RefCell::new(None);
        let mut produce = Some(produce);
        let result = crate::telemetry::timed("commit", |timing| {
            self.commit_admitted(
                |save, capture, snapshot| {
                    let produce = produce
                        .take()
                        .ok_or(CommitError::Context("direct producer already consumed"))?;
                    let mut staged = self.store.cache.constructed().ok();
                    let locators = self.admitted.as_ref().map(|admitted| {
                        Arc::new(layerfs_storage::read::CapturedLocators::new(
                            admitted.clone(),
                        ))
                    });
                    let policy = self.store.policy().construction();
                    let capacities = policy.capacities();
                    let digests = super::digests::StoreDigests(&*self.store.history);
                    let mut sink = Staging {
                        sink: save.captured_sink(),
                        constructed: staged.as_mut(),
                    };
                    let piped = super::pipeline::construct(
                        save,
                        &mut sink,
                        locators.as_ref(),
                        |objects, consumer| {
                            let ctx = DirectConstruct {
                                objects,
                                digests: &digests,
                                policy,
                                capacities: &capacities,
                                snapshot,
                                capture,
                            };
                            produce(&ctx, consumer)
                        },
                        Result::is_ok,
                    )
                    .map_err(|_| CommitError::Context("commit construction thread not started"))?;
                    let Piped {
                        produced, rejected, ..
                    } = piped;
                    let root = match (produced, rejected) {
                        (Ok(_), true) => {
                            return Err(CommitError::Content {
                                error: ContentError::OutputRejected,
                                provider: None,
                            });
                        }
                        (Ok(root), false) => root,
                        (Err(error), _) => return Err(error),
                    };
                    *constructed.borrow_mut() = staged.map(Arc::new);
                    Ok(Candidate {
                        root,
                        logical: None,
                    })
                },
                || constructed.borrow().clone(),
                || {
                    let staged = constructed.borrow_mut().take().map(Arc::try_unwrap);
                    if let Some(Ok(staged)) = staged {
                        let _ = self.store.cache.admit_constructed(staged);
                    }
                },
                options,
                (CommitVia::Workspace, has_external_changes),
                timing,
            )
        });
        admission.released = match &result {
            Ok(_) => true,
            Err(failure) => failure.locally_settled,
        };
        if let Err(failure) = &result {
            self.retain(failure, None);
        }
        result
    }
}
