//! One shared C5 authority backed by the same Store session as physical packs,
//! on either engine.
use crate::gc::admission::authority::SqliteRelease;
use layerfs_history::CatalogId;
/// History operations retain separate bounded transaction acknowledgement units.
pub struct HistoryProvider {
    pub(crate) engine: crate::backend::Engine,
    pub(crate) sqlite_writer: Option<std::sync::Arc<crate::DeferredSqliteWriter>>,
    pub(crate) catalog_id: CatalogId,
    pub(crate) incarnation: u64,
    pub(crate) cursor_key: [u8; 32],
    /// The Store's small-file threshold: only files at or above it (the
    /// chunked ones) keep a file digest (#91).
    pub(crate) digest_floor: u64,
    /// The Store's 32-byte `trace_salt`: the marker key is the keyed trace
    /// hash over the stack and the normalized path, never a Store-independent
    /// `BLAKE3(path)` (§4.3).
    pub(crate) trace_salt: [u8; 32],
    /// SQLite: intents whose release was refused `Busy` before anything of it
    /// ran. The next ordinary write deletes only rows still matching the
    /// snapshots taken when queuing the refused release ([`Self::write`]); PostgreSQL keeps
    /// its orphans on the session for the next reopen.
    pub(crate) orphans: std::sync::Arc<std::sync::Mutex<Vec<SqliteRelease>>>,
    /// The budget every mark of this Store, and the compaction around it,
    /// sizes its buffers and caches from ([`super::objects::spill::Space`]).
    pub(crate) mark_budget: std::sync::atomic::AtomicU64,
    /// The label of the one call that writes through this handle
    /// ([`Self::held_by`]).
    pub(crate) holder: Option<layerfs_history::WriterLabel>,
}

impl HistoryProvider {
    pub(crate) fn with_sqlite_writer(
        &self,
        writer: std::sync::Arc<crate::DeferredSqliteWriter>,
    ) -> Self {
        Self {
            sqlite_writer: Some(writer),
            ..self.held_by(None)
        }
    }

    /// This catalog for the call that registered the label `holder`: every
    /// write through it first reads that label ([`HistoryCatalog::held`]).
    /// `None` is a call that registered none.
    ///
    /// [`HistoryCatalog::held`]: layerfs_history::HistoryCatalog::held
    #[must_use]
    pub fn held_by(&self, holder: Option<layerfs_history::WriterLabel>) -> Self {
        Self {
            holder,
            engine: self.engine.clone(),
            sqlite_writer: self.sqlite_writer.clone(),
            catalog_id: self.catalog_id,
            incarnation: self.incarnation,
            cursor_key: self.cursor_key,
            digest_floor: self.digest_floor,
            trace_salt: self.trace_salt,
            orphans: self.orphans.clone(),
            mark_budget: std::sync::atomic::AtomicU64::new(self.mark_budget()),
        }
    }

    // A published lookup uses the separate read-only catalog. This catalog
    // also reads inside an owned publication lane, on that lane's session.
    pub(crate) fn sqlite_read_session<'a>(
        &'a self,
        reader: &'a crate::backend::Session,
    ) -> &'a crate::backend::Session {
        self.sqlite_writer
            .as_ref()
            .and_then(|writer| writer.get())
            .map_or(reader, |writer| &writer.storage.session)
    }

    pub(crate) fn sqlite_write_session<'a>(
        &'a self,
        session: &'a std::sync::Arc<crate::backend::Session>,
    ) -> Result<&'a std::sync::Arc<crate::backend::Session>, crate::backend::error::BackendError>
    {
        match &self.sqlite_writer {
            Some(writer) => Ok(&writer.start_writer()?.storage.session),
            None => Ok(session),
        }
    }

    /// Changes the budget the buffers and caches of this Store's marks and
    /// compactions are sized from. It only sizes them: the same steps run
    /// with every value, and what they find does not depend on it. No
    /// product caller sets it; the bounded-memory tests run the smallest
    /// budget on small Stores to cross the bounds a large Store crosses.
    #[doc(hidden)]
    pub fn set_mark_budget(&self, bytes: u64) {
        self.mark_budget
            .store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn mark_budget(&self) -> u64 {
        self.mark_budget.load(std::sync::atomic::Ordering::Relaxed)
    }
}
