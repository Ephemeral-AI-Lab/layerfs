//! Batched derived directory child counts.
use super::*;

impl CanonicalClient {
    /// The remembered child-directory counts of `roots`, in order.
    pub(crate) fn directory_counts(&self, roots: &[ObjectId]) -> ContentResult<Vec<Option<u64>>> {
        let mut state = self.state()?;
        Ok(roots.iter().map(|root| state.counts.get(*root)).collect())
    }
    /// Remembers derived counts for a batch of directories under one lock.
    pub(crate) fn remember_directory_counts(
        &self,
        entries: &[(ObjectId, u64)],
    ) -> ContentResult<()> {
        let mut state = self.state()?;
        for &(root, count) in entries {
            state.counts.insert(root, count);
            state.work.directory_count_scans = state.work.directory_count_scans.saturating_add(1);
        }
        Ok(())
    }
}
