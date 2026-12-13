//! Ephemeral independent read-only Store reader for parallel local reads.
//!
//! Each `AuxStoreReader` owns its own read-only Store connection and `ReadCache`,
//! eliminating contention on a Workspace's single `ReadSession` mutex during
//! parallel read-only work (such as APFSX root synthesis and lazy HTTP backing).

use std::{
    cell::RefCell,
    sync::{Arc, Mutex},
};

use crate::store::PortError;
use crate::workspace::bind::reader::StoreReader;
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId};
use layerfs_storage::{ReadCache, StorageResult};

thread_local! {
    static AUX_READ_CACHE: RefCell<Option<ReadCache>> = const { RefCell::new(None) };
}

/// Independent read-only Store reader (`Send + Sync`) backed by thread-local
/// `ReadCache` decompression workspaces.
pub struct AuxStoreReader {
    reader: Mutex<StoreReader>,
}

impl AuxStoreReader {
    pub(crate) fn new(reader: StoreReader) -> StorageResult<Self> {
        Ok(Self {
            reader: Mutex::new(reader),
        })
    }

    fn read_objects(&self, ids: &[ObjectId], budget: usize) -> ContentResult<Vec<Vec<u8>>> {
        let reader = self
            .reader
            .lock()
            .map_err(|_| PortError::Poisoned.object_demand())?;
        AUX_READ_CACHE.with(|slot| {
            let mut borrow = slot.borrow_mut();
            let cache = match borrow.as_mut() {
                Some(c) => c,
                None => borrow.insert(
                    ReadCache::new().map_err(|err| PortError::Storage(err).object_demand())?,
                ),
            };
            reader
                .storage
                .read_with(cache, ids, budget)
                .map_err(|err| PortError::Storage(err).object_demand())
        })
    }
    /// Reads logical file lengths of `ids` directly through this reader's
    /// independent read-only Store connection.
    pub fn file_lengths(&self, ids: &[ObjectId]) -> Result<Vec<u64>, Arc<PortError>> {
        let reader = self
            .reader
            .lock()
            .map_err(|_| Arc::new(PortError::Poisoned))?;
        reader
            .storage
            .reader()
            .and_then(|r| r.file_lengths(ids))
            .map_err(|err| Arc::new(PortError::Storage(err)))
    }
}

impl AuthenticatedObjects for AuxStoreReader {
    fn authenticates_upstream(&self) -> bool {
        true
    }

    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.read_objects(ids, usize::MAX)
    }

    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        let reader = self
            .reader
            .lock()
            .map_err(|_| PortError::Poisoned.object_demand())?;
        reader
            .storage
            .canonical_lengths(ids)
            .map_err(|err| PortError::Storage(err).object_demand())
    }

    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        _scope: layerfs_telemetry::timer::TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.read_objects(ids, bytes)
    }
}
