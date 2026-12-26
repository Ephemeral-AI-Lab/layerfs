//! Lengths of base files, remembered in the client's cache allowance.
use crate::base::streams::{Binding, Sibling, SIBLING_BUDGET_DIVISOR, SIBLING_PREFETCH_MIN_CACHE};
use crate::{CanonicalClient, WorkspaceError, WorkspaceResult};
use layerfs_content::{ContentError, ObjectId};
use std::sync::Arc;

impl CanonicalClient {
    /// The length provider's own answer, asked every time: nothing is
    /// remembered and nothing remembered is used. Commit construction checks
    /// a captured file against it.
    pub(crate) fn provided_length(&self, id: ObjectId) -> WorkspaceResult<u64> {
        self.lengths
            .as_ref()
            .ok_or(WorkspaceError::MissingLengthProvider)?
            .file_length(id)
    }
    /// Whether the length of `id` is remembered, without a demand.
    pub(crate) fn remembers_length(&self, id: ObjectId) -> bool {
        self.state()
            .is_ok_and(|mut state| state.cache.length(id).is_some())
    }
    /// Refill an evicted length from an exact immutable binding the sibling
    /// budget still retains. A miss follows the ordinary directory-window path.
    pub(crate) fn restore_sibling_length(
        &self,
        dir: Binding,
        name: &[u8],
        serial: u64,
        root: ObjectId,
    ) -> WorkspaceResult<bool> {
        if self.resident || self.lengths.is_none() {
            return Ok(false);
        }
        let mut state = self.state()?;
        if state.cache.length(root).is_some() {
            return Ok(true);
        }
        let Some(length) = state.streams.sibling_length(dir, name, serial, root) else {
            return Ok(false);
        };
        let Some(evictions) = state.cache.remember_length(root, length) else {
            return Ok(false);
        };
        state.work.evictions = state.work.evictions.saturating_add(evictions);
        Ok(true)
    }

    /// Batches missing lengths and remembers singly linked base bindings.
    pub(crate) fn provide_lengths_in_directory(
        &self,
        dir: Binding,
        ids: &[ObjectId],
        siblings: &[Sibling<'_>],
    ) -> WorkspaceResult<()> {
        self.provide_lengths(ids)?;
        self.remember_siblings(dir, siblings)
    }
    /// Remembers the lengths of `ids`, those not remembered yet in one demand.
    pub(crate) fn provide_lengths(&self, ids: &[ObjectId]) -> WorkspaceResult<()> {
        let Some(provider) = self.lengths.as_ref().filter(|_| !self.resident) else {
            return Ok(());
        };
        let wanted: Vec<ObjectId> = {
            let mut state = self.state()?;
            let mut wanted: Vec<ObjectId> = ids
                .iter()
                .copied()
                .filter(|id| state.cache.length(*id).is_none())
                .collect();
            wanted.sort_unstable();
            wanted.dedup();
            wanted
        };
        if wanted.is_empty() {
            return Ok(());
        }
        let values = provider.file_lengths(&wanted)?;
        if values.len() != wanted.len() {
            return Err(ContentError::BatchCardinality {
                requested: wanted.len(),
                returned: values.len(),
            }
            .into());
        }
        let mut state = self.state()?;
        for (id, length) in wanted.into_iter().zip(values) {
            let evictions = state.cache.remember_length(id, length).unwrap_or(0);
            state.work.evictions = state.work.evictions.saturating_add(evictions);
        }
        Ok(())
    }
    /// Whether the length of `id` costs a demand that may as well ask for
    /// others: it is not remembered, this client asks the Store, and its cache
    /// has room for lengths nobody asked for yet.
    pub(crate) fn asks_more_lengths_with(&self, id: ObjectId) -> bool {
        self.lengths.is_some()
            && !self.resident
            && self.state().is_ok_and(|mut state| {
                state.cache.capacity() >= SIBLING_PREFETCH_MIN_CACHE
                    && state.cache.length(id).is_none()
            })
    }
    /// Remembers those of `siblings`, singly linked in `dir`, whose lengths
    /// are known, for the batches that read small files.
    pub(crate) fn remember_siblings(
        &self,
        dir: Binding,
        siblings: &[Sibling<'_>],
    ) -> WorkspaceResult<()> {
        if self.lengths.is_none() || self.resident {
            return Ok(());
        }
        let mut state = self.state()?;
        let cap = state.cache.capacity();
        if cap >= SIBLING_PREFETCH_MIN_CACHE {
            let window: Vec<_> = siblings
                .iter()
                .filter_map(|entry| {
                    let length = state.cache.length(entry.root)?;
                    Some((Arc::from(entry.name), entry.serial, entry.root, length))
                })
                .collect();
            let charged = state.streams.remember_directory_siblings(
                dir,
                window,
                cap / SIBLING_BUDGET_DIVISOR,
            );
            let evictions = state.cache.set_sibling_bytes(charged);
            state.work.evictions = state.work.evictions.saturating_add(evictions);
        }
        Ok(())
    }
}
impl crate::FileLengths for CanonicalClient {
    /// The length of one regular file's content root, for its attributes.
    /// It is a pure function of that immutable root, so an answer the
    /// provider gave once is remembered in the cache's own allowance and
    /// returned from memory afterwards, with no provider demand. A
    /// memory-only client answers nothing else. An evicted answer costs one
    /// more provider demand and nothing else.
    fn file_length(&self, id: ObjectId) -> WorkspaceResult<u64> {
        if let Some(length) = self.state()?.cache.length(id) {
            return Ok(length);
        }
        let length = self.provided_length(id)?;
        let mut state = self.state()?;
        let evictions = state.cache.remember_length(id, length).unwrap_or(0);
        state.work.evictions = state.work.evictions.saturating_add(evictions);
        Ok(length)
    }
}
