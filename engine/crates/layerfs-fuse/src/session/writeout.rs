//! Write-out failures of a writeback mount, by serial.
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// The serials whose write-out failed on a writeback mount: a WRITE the
/// daemon refused, or a drain's `fsync` that answered an error. The kernel
/// reports the error to the writer at `fsync`, `close` or `msync`; this
/// record is what the next Commit refuses with. One entry per file, however
/// many WRITEs of it failed. Beside it, the serials a Commit refused while
/// its drain's `fsync` had failed: their write-outs could still be running.
#[derive(Clone, Debug, Default)]
pub(crate) struct Writeouts(Arc<Mutex<Record>>);
#[derive(Debug, Default)]
struct Record {
    pending: BTreeSet<u64>,
    early: BTreeSet<u64>,
}
impl Writeouts {
    fn record(&self) -> MutexGuard<'_, Record> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub fn refused(&self, serial: u64) {
        self.record().pending.insert(serial);
    }
    /// The recorded serials in order; the record is empty afterwards.
    pub fn take(&self) -> Vec<u64> {
        std::mem::take(&mut self.record().pending)
            .into_iter()
            .collect()
    }
    /// A refusal named `serials` before their write-outs were known over.
    pub fn named_early(&self, serials: &[u64]) {
        self.record().early.extend(serials);
    }
    /// Those of `serials` such a refusal named.
    pub fn early(&self, serials: &[u64]) -> Vec<u64> {
        let record = self.record();
        serials
            .iter()
            .copied()
            .filter(|serial| record.early.contains(serial))
            .collect()
    }
}
