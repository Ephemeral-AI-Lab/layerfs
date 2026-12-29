//! A candidate's validation, before the publication lane and inside it.
use crate::store::{BoundWorkspace, CommitError};
use crate::workspace::bind::run::checked_base;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_history::BranchSnapshot;
use layerfs_overlay::Capture;
use layerfs_vfs::{CanonicalCache, CanonicalClient, ConstructedObjects};
use std::sync::Arc;

/// The private cache allowance of one validation over a built set: the
/// candidate's root, the pages down to its root inode and that directory's
/// first page and attributes.
const VALIDATION_CACHE_BYTES: usize = 4 * 1024 * 1024;

impl BoundWorkspace {
    /// Checks the candidate root as the next base of `target` and prepares
    /// its local install; reads only immutable objects. What `built` holds
    /// (the objects this Commit's construction built, which its Save has
    /// finished) is checked from those bytes; anything else is read through
    /// the Workspace's own reader, opened at bind (#95: a Commit opens no
    /// control reader for them), or, `in_lane`, through a reader that needs
    /// no lane of its own ([`crate::store::Store::ports_in_lane`]). The checks
    /// are the same every way, and the install gets the Workspace's ordinary
    /// client: neither the built set nor the lane's reader is kept.
    pub(super) fn validate_candidate(
        &self,
        target: &BranchSnapshot,
        candidate: FilesystemRootId,
        capture: Capture,
        original_base: &layerfs_vfs::BaseView,
        built: Option<Arc<ConstructedObjects>>,
        in_lane: bool,
    ) -> Result<layerfs_vfs::PreparedBase, CommitError> {
        let mut next = target.clone();
        next.effective_root = candidate.0;
        let own = self.store.ports_for(target.scope, self.identity);
        let ordinary = own.client();
        let (ports, reads) = if in_lane {
            let ports = self.store.ports_in_lane(target.scope, self.identity);
            let reads = ports.client();
            (ports, reads)
        } else {
            (own, ordinary.clone())
        };
        // A private allowance: the built bytes reach the shared cache only
        // once the Commit is published (`admit_constructed`).
        let client = match built {
            Some(objects) => Arc::new(CanonicalClient::with_cache(
                Arc::new(super::captured::Built {
                    objects,
                    store: reads,
                }),
                Some(ports.clone()),
                Arc::new(CanonicalCache::new(VALIDATION_CACHE_BYTES)),
            )),
            None => reads,
        };
        let checked =
            checked_base(client.clone(), &next).map_err(|error| CommitError::Content {
                error,
                provider: ports
                    .failure()
                    .unwrap_or_else(|error| Some(Arc::new(error))),
            })?;
        if checked.root().root_inode() != original_base.root().root_inode() {
            return Err(CommitError::Context(
                "candidate changes root inode identity",
            ));
        }
        let prepared = self
            .workspace
            .scoped(client)
            .map_err(CommitError::Workspace)?
            .prepare_base_install(capture, candidate)
            .map_err(CommitError::Workspace)?;
        Ok(prepared.with_client(ordinary))
    }
}
