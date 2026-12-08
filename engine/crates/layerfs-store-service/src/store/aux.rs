//! Ephemeral independent read-only Store reader for parallel local reads.
//!
//! Each `AuxStoreReader` owns its own read-only Store connection and `ReadCache`,
//! eliminating contention on a Workspace's single `ReadSession` mutex during
//! parallel read-only work (such as APFSX root synthesis and lazy HTTP backing).

use std::sync::Mutex;

use crate::store::PortError;
use crate::workspace::bind::reader::StoreReader;
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId};
use layerfs_storage::{ReadCache, StorageResult};

struct Inner {
    reader: StoreReader,
    cache: ReadCache,
}

/// Independent read-only Store reader with its own storage caches.
pub struct AuxStoreReader {
    inner: Mutex<Inner>,
}

impl AuxStoreReader {
    pub(crate) fn new(reader: StoreReader) -> StorageResult<Self> {
        Ok(Self {
            inner: Mutex::new(Inner {
                reader,
                cache: ReadCache::new()?,
            }),
        })
    }

    fn read_objects(&self, ids: &[ObjectId], budget: usize) -> ContentResult<Vec<Vec<u8>>> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| PortError::Poisoned.object_demand())?;
        let Inner { reader, cache } = &mut *inner;
        reader
            .storage
            .read_with(cache, ids, budget)
            .map_err(|err| PortError::Storage(err).object_demand())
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
        let inner = self
            .inner
            .lock()
            .map_err(|_| PortError::Poisoned.object_demand())?;
        inner
            .reader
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
