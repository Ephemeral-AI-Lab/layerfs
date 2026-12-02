//! The lock of a table every holder leaves whole (layerfs-project#211).
use std::sync::{Mutex, MutexGuard, PoisonError};

/// One table of the daemon's application state: its slots, retained failures
/// and startup phase, or its socket fences. Every holder leaves its table
/// whole wherever it can panic: a slot is taken or freed in one step, a
/// record is pushed whole, a value is replaced before the old one is dropped.
/// A panic in one holder therefore costs that holder alone: the next one
/// takes the table as it is, and neither the accept loop nor a control call
/// is refused. State a panic could leave half-changed takes its own lock,
/// not this one.
pub struct Table<T>(Mutex<T>);

impl<T> Table<T> {
    pub fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    /// The table's guard, also when a holder panicked with it.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
