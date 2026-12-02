//! The kind-5 name key (design D, #848 §6.5).
//!
//! Every named registration (a mount that names its Sandbox, placed or
//! place-less) takes one shared key, `hash(catalog, sandbox)`, before it
//! re-reads the durable record and inserts its intent; the sweep takes the
//! same key exclusively across its record check, its fresh per-generation
//! read, its phase marker and its deletes. PostgreSQL takes it as a session
//! advisory key; SQLite has no advisory keys, so the same contract is a
//! shared/exclusive `flock` on a file in the Store's own directory (the one
//! directory both the Store daemon and the sweep open).
//!
//! This module holds only the vocabulary: the ticket a caller holds and the
//! no-op ticket a catalog without admission gives. The backend that takes
//! the real key implements it.

use crate::error::HistoryResult;

/// One held name key. Dropping it releases the key, best effort; [`Self::release`]
/// reports a release that failed.
///
/// PostgreSQL's session advisory key and SQLite's `flock` are both released
/// when the process ends, so a crash never leaves the name locked: the next
/// sweep or registration takes it again.
pub trait GcNameKey: Send {
    /// Releases the key. A key the server already released (a lost session)
    /// releases successfully: nothing is held any more.
    ///
    /// # Errors
    ///
    /// The backend's own error when the release statement fails.
    fn release(self: Box<Self>) -> HistoryResult<()>;
}

/// The name key of a catalog that keeps no admission keys (a test double, or
/// a Store opened without the GC admission surface): nothing is held, and a
/// release succeeds.
pub struct Unlocked;

impl GcNameKey for Unlocked {
    fn release(self: Box<Self>) -> HistoryResult<()> {
        Ok(())
    }
}
