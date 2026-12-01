//! Write-out failures of a writeback mount, by serial.
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// The serials whose write-out failed on a writeback mount: a WRITE the
/// daemon refused, or a drain's `fsync` that answered an error. The kernel
/// reports the error to the writer at `fsync`, `close` or `msync`; this
/// record is what the next Commit refuses with, and what refuses a normal
/// unmount until a Commit has. One entry per file, however many WRITEs of it
/// failed. Beside it, the marks: the serials a Commit refused, over a failed
/// `fsync`, while their write-outs could still be running. A mark ends once a
/// drain's `fsync` of the file succeeds, or once a Commit reads the record
/// with no writable handle of the file left.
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
    /// The recorded serials in order, the record left as it is.
    pub fn pending(&self) -> Vec<u64> {
        self.record().pending.iter().copied().collect()
    }
    /// A drain's `fsync` of `serial` succeeded: every write-out of it was
    /// answered, so its mark ends.
    pub fn flushed(&self, serial: u64) {
        self.record().early.remove(&serial);
    }
    /// After a Commit read the record: marks `named`, a refusal's serials,
    /// and keeps only the marks of `running`, the serials whose write-outs
    /// can still be running.
    pub fn settle(&self, running: &BTreeSet<u64>, named: &[u64]) {
        let mut record = self.record();
        record.early.extend(named);
        record.early.retain(|serial| running.contains(serial));
    }
    /// Those of `serials` that are marked.
    pub fn early(&self, serials: &[u64]) -> Vec<u64> {
        let record = self.record();
        serials
            .iter()
            .copied()
            .filter(|serial| record.early.contains(serial))
            .collect()
    }
}
