//! A Store that does one thing just before its first publication, a known
//! point of an import: a test changes the source there, or waits.
use super::memory_metadata::MemoryMetadata;
use layerfs_content::ObjectId;
use layerfs_storage::{
    location::{InodeValueRow, LocatedChains, LocatedObject, SignatureRow},
    policy::StoragePolicy,
    port::*,
};
use std::sync::{Arc, Mutex};

/// Objects that fill the first publication of an import and more.
pub const PUBLISHED: usize = 6_000;

pub struct AtFirstPublication {
    inner: Arc<dyn PackPersistence>,
    act: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl AtFirstPublication {
    pub fn new(act: impl FnOnce() + Send + 'static) -> Self {
        Self::over(Arc::new(MemoryMetadata::default()), act)
    }
    /// The same over `inner`, whose own ways to read and publish an import
    /// takes as without this.
    pub fn over(inner: Arc<dyn PackPersistence>, act: impl FnOnce() + Send + 'static) -> Self {
        Self {
            inner,
            act: Mutex::new(Some(Box::new(act))),
        }
    }
    fn act(&self) {
        let act = self.act.lock().unwrap().take();
        if let Some(act) = act {
            act();
        }
    }
}
impl PackPersistence for AtFirstPublication {
    fn publish(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.act();
        self.inner.publish(batch)
    }
    fn publish_captured_tail(&self, batch: &Publication) -> Result<Published, PersistenceError> {
        self.act();
        self.inner.publish_captured_tail(batch)
    }
    fn read_groups(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<GroupReadAnswer>,
    ) -> Result<(), PersistenceError> {
        self.inner.read_groups(reads, out)
    }
    fn read_groups_classified(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<Result<GroupReadAnswer, PersistenceError>>,
    ) -> Result<(), PersistenceError> {
        self.inner.read_groups_classified(reads, out)
    }
    fn whole_pack_bytes(&self) -> usize {
        self.inner.whole_pack_bytes()
    }
    fn batched_chain_reads(&self) -> bool {
        self.inner.batched_chain_reads()
    }
    fn publication_bytes(&self) -> u64 {
        self.inner.publication_bytes()
    }
    fn publication_pack_cost(
        &self,
        pack: &PublishedPack,
    ) -> Result<(usize, u64), PersistenceError> {
        self.inner.publication_pack_cost(pack)
    }
    fn locate_chains(
        &self,
        roots: &[ObjectId],
        rows: &mut Vec<LocatedObject>,
        chains: &mut LocatedChains,
    ) -> Result<(), PersistenceError> {
        self.inner.locate_chains(roots, rows, chains)
    }
    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        self.inner.policy()
    }
    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        self.inner.locate(ids, out)
    }
    fn read_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        self.inner.reserve(request)
    }
}
