//! The lock of a table every holder leaves whole (layerfs-project#211).
use std::sync::{Mutex, MutexGuard, PoisonError};

/// State table holding admission slots and startup phase. Every holder leaves
/// it whole on panic, so a panic costs that holder alone. State a panic could
/// leave in a partial form takes its own lock.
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
