//! Exact memory ownership counts; map allocation and process RSS are separate.
use super::OpenState;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OpenStateCounts {
    pub kernel_entries: u64,
    pub directory_parents: u64,
    pub file_handles: u64,
    /// Always 0: kept so that observations keep their fields and order.
    pub file_reads: u64,
    /// Always 0, as above.
    pub lookup_owners: u64,
    pub file_custody: u64,
    pub orphan_files: u64,
    /// Always 0: kept so that observations keep their fields and order.
    pub generation_waits: u64,
    pub mounts: u64,
    pub directory_handles: u64,
    pub cookie_pages: u64,
}
impl OpenStateCounts {
    /// Fixed-width values for an original observation, in the declared order.
    pub fn values(self) -> [u64; 11] {
        [
            self.kernel_entries,
            self.directory_parents,
            self.file_handles,
            self.file_reads,
            self.lookup_owners,
            self.file_custody,
            self.orphan_files,
            self.generation_waits,
            self.mounts,
            self.directory_handles,
            self.cookie_pages,
        ]
    }
}
impl OpenState {
    /// Files with a reference of any kind. Those with a custody row, the open
    /// ones, are few; most have only their lookup row.
    fn referenced_files(&self) -> u64 {
        let lookups = &self.kernel.rows;
        let others = self.custody.rows.keys();
        let others = others.filter(|serial| !lookups.contains_key(&(**serial as u64)));
        (lookups.len() + others.count()) as u64
    }
    /// Each count is its map's length; the maps roll back with the turn.
    pub fn snapshot(&self) -> OpenStateCounts {
        OpenStateCounts {
            kernel_entries: self.kernel.rows.len() as u64,
            directory_parents: self.parents.rows.len() as u64,
            file_handles: self.files.len() as u64,
            file_reads: 0,
            lookup_owners: 0,
            file_custody: self.referenced_files(),
            orphan_files: self.orphans.owners.rows.len() as u64,
            generation_waits: 0,
            mounts: self.mount.is_some() as u64,
            directory_handles: self.directories.len() as u64,
            cookie_pages: self.cookies.values().map(|s| s.offsets.len() as u64).sum(),
        }
    }
}
