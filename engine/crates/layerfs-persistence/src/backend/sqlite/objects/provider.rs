//! Shared physical provider; Objects and Metadata use one transaction boundary.
//! Object locates, pack reads and inode-value reads see only immutable rows
//! and run without one (`Session::read_immutable`); every other call keeps
//! its transaction.
use crate::{backend::Session, publication, storage::metadata};
use layerfs_content::ObjectId;
use layerfs_storage::{
    location::{InodeValueRow, LocatedObject, SignatureRow},
    port::*,
    StoragePolicy,
};
use std::sync::Arc;
/// Application-owned bounded physical persistence over the combined Store.
pub struct StorageProvider {
    pub(crate) session: Arc<Session>,
}
impl StorageProvider {
    /// One consistent copy of the live Store to `destination`, which must not
    /// exist, written by `VACUUM INTO` in one read transaction on a separate
    /// read-only connection, so each table is one contiguous run (#510).
    /// The result is closed, in WAL mode, has no sidecar and keeps
    /// the source's schema version, ready for the sealed-Store install. A
    /// busy source is reported `Busy`, never retried; on failure an
    /// incomplete destination may remain for the caller to remove.
    pub fn snapshot(
        &self,
        destination: &std::path::Path,
    ) -> Result<crate::SealedStore, PersistenceError> {
        self.session.snapshot(destination, &mut |_, _| ())
    }
    /// [`Self::snapshot`], calling `progress(done, total)` with the bytes
    /// written and a bound of the copy's size while it runs (#506 E4).
    pub fn snapshot_observed(
        &self,
        destination: &std::path::Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<crate::SealedStore, PersistenceError> {
        self.session.snapshot(destination, progress)
    }
    /// Read-only counters from this already-open session, without a SQL query.
    /// Application observers need no history or acquisition capability.
    pub fn diagnostics(&self) -> Result<crate::SqlWork, PersistenceError> {
        self.session.diagnostics().map_err(Into::into)
    }
}
impl PackPersistence for StorageProvider {
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        self.session.run(false, |tx| metadata::policy::read(tx))
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        self.session
            .read_immutable(|tx| metadata::locations::read(tx, ids, out))
    }
    fn read_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        self.session
            .read_immutable(|tx| crate::storage::objects::read(tx, ids, out))
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.session
            .read_immutable(|tx| crate::backend::sqlite::objects::selection::read(tx, id, plan))
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.session.read_immutable(|tx| {
            crate::backend::sqlite::objects::selection::read_scoped(tx, id, plan)
        })
    }
    fn locate_places(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<layerfs_storage::location::ObjectLocation>,
    ) -> Result<(), PersistenceError> {
        self.session
            .read_immutable(|tx| crate::backend::metadata_locations::places(tx, ids, out))
    }
    fn reads_ranges(&self) -> bool {
        !self.session.layout.uses_units()
    }
    fn visit_packs(
        &self,
        ids: &[i64],
        visit: &mut layerfs_storage::port::VisitPack<'_>,
    ) -> Result<(), PersistenceError> {
        self.session
            .read_immutable(|tx| crate::backend::sqlite::objects::selection::visit(tx, ids, visit))
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        self.session
            .read_immutable(|tx| metadata::values::read(tx, ordinals, out))
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        out.clear();
        self.session
            .run(false, |tx| metadata::signatures::read(tx, out))
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        self.session
            .run(true, |tx| metadata::allocation::reserve(tx, request))
    }
    fn publication_pack_cost(
        &self,
        pack: &PublishedPack,
    ) -> Result<(usize, u64), PersistenceError> {
        match self.session.layout {
            crate::SqlitePackLayout::Monolithic => Ok((1, pack.body().len() as u64)),
            crate::SqlitePackLayout::GroupRows | crate::SqlitePackLayout::GroupRowsIndexed => {
                crate::backend::sqlite::objects::layout::cost(pack)
            }
        }
    }
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        publication::validate(batch, self.publication_bytes())?;
        if self.session.layout.uses_units() {
            crate::backend::sqlite::objects::layout::validate_batch(batch)?;
        }
        // Only pack bytes are guarded; metadata-only batches may use the margin.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if !batch.packs.is_empty() {
            let bytes = batch
                .packs
                .iter()
                .map(|pack| pack.body().len() as u64)
                .sum();
            crate::backend::sqlite::lifecycle::headroom::admit(&self.session.path, bytes)?;
        }
        self.session.run(true, |tx| publication::publish(tx, batch))
    }
}
