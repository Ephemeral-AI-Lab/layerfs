//! Preserve acknowledged writes even if a later count or binding write fails.
use super::outcome::CommitFailure;
use crate::store::{BoundWorkspace, CommitError};
use crate::telemetry::phase;
use layerfs_storage::{Save, WriteOutcome};
use layerfs_telemetry::timer::{Active, TimingScope};

impl BoundWorkspace {
    /// A merge after a head move adds to the initial Save's counts. Only the
    /// finish itself belongs to the caller's timing interval.
    pub(super) fn finish_merge_save(
        &self,
        save: Save<'_>,
        retained: &mut CommitFailure,
        timing: &TimingScope<'_, Active>,
        name: &'static str,
    ) -> Result<(), CommitError> {
        let saved = phase(timing, name, || save.finish().map_err(CommitError::Storage))?;
        self.store.note_save(&saved);
        if let Some(total) = retained.saved.as_mut() {
            total.inserted += saved.inserted;
            total.reused += saved.reused;
            total.full_records += saved.full_records;
            total.prefix_records += saved.prefix_records;
            total.packs += saved.packs;
            total.canonical_bytes += saved.canonical_bytes;
            total.stored_bytes += saved.stored_bytes;
            total.metadata_bytes += saved.metadata_bytes;
        }
        Ok(())
    }

    pub(super) fn settle_saved(&self, saved: WriteOutcome, retained: &mut CommitFailure) {
        self.store.note_save(&saved);
        retained.saved = Some(saved);
    }
}
