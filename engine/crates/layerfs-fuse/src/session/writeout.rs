//! Write-out WRITEs a writeback mount's daemon refused, by serial.
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, PoisonError},
};

/// The serials whose write-out a refused WRITE lost on a writeback mount.
/// The kernel reports the error to the writer at `fsync`, `close` or
/// `msync`; this record is what the next Commit refuses with. One entry per
/// file, however many WRITEs of it failed.
#[derive(Clone, Debug, Default)]
pub(crate) struct Writeouts(Arc<Mutex<BTreeSet<u64>>>);
impl Writeouts {
    pub fn refused(&self, serial: u64) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(serial);
    }
    /// The recorded serials in order; the record is empty afterwards.
    pub fn take(&self) -> Vec<u64> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *held).into_iter().collect()
    }
}
