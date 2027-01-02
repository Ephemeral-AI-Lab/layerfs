//! Private construction records. Merge and Commit each own their index.
//! Keys seek directly into packed rows and pages stop at either envelope.
//! Save pack caching is separate and never participates in note access.

use super::{memory_rows::MemoryRows, merge_rows};
use layerfs_content::{
    ContentError, ContentResult, EditRecordApply, EditRecordChange, EditRecordExpected,
    EditRecordKey, IndexedEditBacking, IndexedRecordPage,
};
use layerfs_storage::port::PersistenceError;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Expiry of legacy SQLite merge rows from older releases.
pub const MERGE_LEASE: Duration = Duration::from_secs(600);
pub(crate) const WINDOW: usize = 64;
const BATCH_BYTES: usize = 64 * 1024;
/// Grow the private index on demand up to the addressable allocation size.
/// Explicit smaller limits still bound individual callers.
pub const RESIDENT_BYTES: usize = isize::MAX as usize;

/// Work performed by the operation's private records.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MergeRecordsWork {
    /// Keys examined by point reads, guards and entry pages.
    pub keys_read: u64,
    /// Present keys among those examined.
    pub buffer_hits: u64,
    /// Guarded batches.
    pub batches: u64,
    /// Changes submitted in those batches.
    pub changes: u64,
    /// Current packed allocation, or the largest sample when aggregated.
    pub pending_allocated_bytes: u64,
    /// Largest allocation held after an individual mutation.
    pub peak_allocated_bytes: u64,
    /// Key slots visited by ordered windows, including lookahead.
    pub window_visited: u64,
}

impl MergeRecordsWork {
    /// Accumulate work and keep memory high-water marks separate from totals.
    pub fn add(&mut self, other: Self) {
        self.keys_read += other.keys_read;
        self.buffer_hits += other.buffer_hits;
        self.batches += other.batches;
        self.changes += other.changes;
        self.window_visited += other.window_visited;
        self.pending_allocated_bytes = self
            .pending_allocated_bytes
            .max(other.pending_allocated_bytes);
        self.peak_allocated_bytes = self.peak_allocated_bytes.max(other.peak_allocated_bytes);
    }
}

/// The optional local folder used by a Save for private packs.
/// Merge and Commit notes are independent of its availability.
#[derive(Clone, Default)]
pub struct MergeScratch {
    directory: Option<Arc<Path>>,
}

impl MergeScratch {
    /// Enable pack caching on a local disk only.
    pub fn local(directory: PathBuf) -> Self {
        Self {
            directory: crate::storage::local_disk::local_filesystem(&directory)
                .ok()
                .map(|_| directory.into()),
        }
    }

    /// Remove abandoned private files at daemon startup.
    pub fn sweep(&self) {
        if let Some(directory) = self.directory() {
            merge_rows::sweep(directory);
        }
    }

    /// Local pack folder, if available.
    pub fn directory(&self) -> Option<&Path> {
        self.directory.as_deref()
    }

    /// Optional PostgreSQL Save pack cache.
    pub fn pack_spills(&self) -> Option<Arc<dyn layerfs_storage::port::PackSpills>> {
        self.pack_spills_within(layerfs_storage::policy::SPILL_PROCESS_BYTES)
    }

    pub(crate) fn pack_spills_within(
        &self,
        process_bytes: usize,
    ) -> Option<Arc<dyn layerfs_storage::port::PackSpills>> {
        Some(Arc::new(super::packs::PackSpillFolder {
            directory: self.directory.clone()?,
            process_bytes,
        }))
    }

    /// A fresh private index with a caller-supplied budget.
    pub fn begin(&self, resident_bytes: usize) -> MergeRecords {
        MergeRecords::memory(resident_bytes)
    }
}

/// Only the owner of this operation can address its rows. A failed allocation
/// discards the private index and makes all later calls terminal.
pub struct MergeRecords {
    rows: MemoryRows,
    budget: usize,
    left: usize,
    failure: Option<PersistenceError>,
    work: MergeRecordsWork,
}

impl MergeRecords {
    /// Open an empty index. No filesystem or Store access is required.
    pub fn memory(budget: usize) -> Self {
        Self {
            rows: MemoryRows::default(),
            budget,
            left: budget,
            failure: None,
            work: MergeRecordsWork::default(),
        }
    }

    /// Unused capacity for a nested scope while this index is inactive.
    pub fn remaining_bytes(&self) -> usize {
        self.left
    }

    /// The original refusal, if any.
    pub fn failure(&self) -> Option<&PersistenceError> {
        self.failure.as_ref()
    }

    /// Current occupation and cumulative work.
    pub fn work(&self) -> MergeRecordsWork {
        MergeRecordsWork {
            pending_allocated_bytes: (self.budget - self.left) as u64,
            ..self.work
        }
    }

    /// Return counters and release all remaining records.
    pub fn end(self) -> MergeRecordsWork {
        self.work()
    }

    fn check(&self) -> ContentResult<()> {
        if self.failure.is_some() {
            return Err(refused());
        }
        Ok(())
    }

    fn charged<T>(&mut self, result: Option<T>) -> ContentResult<T> {
        let Some(value) = result else {
            self.rows = MemoryRows::default();
            self.left = self.budget;
            self.failure = Some(PersistenceError::Refused {
                status: if self.budget == RESIDENT_BYTES {
                    "Capacity: cannot allocate memory for private construction records".into()
                } else {
                    format!(
                        "Capacity: private construction records cannot fit within {} bytes",
                        self.budget
                    )
                },
            });
            return Err(refused());
        };
        self.work.peak_allocated_bytes = self
            .work
            .peak_allocated_bytes
            .max((self.budget - self.left) as u64);
        Ok(value)
    }

    fn lookup(&mut self, key: &EditRecordKey) -> Option<&[u8]> {
        let value = self.rows.get(key);
        self.work.keys_read += 1;
        self.work.buffer_hits += u64::from(value.is_some());
        value
    }
}

fn refused() -> ContentError {
    ContentError::ProviderFailure {
        what: "private construction records",
    }
}

impl IndexedEditBacking for MergeRecords {
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.check()?;
        Ok(self.lookup(&key).map(<[u8]>::to_vec))
    }

    fn take(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        let value = self.get(key)?;
        if value.is_some() {
            // We hold the only mutable reference. Removing an existing slot
            // can only release capacity and requires no second guard copy.
            self.rows
                .put(key, None, &mut self.left)
                .expect("removing a slot cannot grow the index");
            self.work.changes += 1;
        }
        Ok(value)
    }

    fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        self.check()?;
        if keys.len() > WINDOW {
            return Err(ContentError::ProviderFailure {
                what: "merge record window",
            });
        }
        Ok(keys
            .iter()
            .map(|key| self.lookup(key).map(<[u8]>::to_vec))
            .collect())
    }

    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        self.check()?;
        let bytes = changes
            .iter()
            .map(|c| c.value.as_ref().map_or(0, Vec::len))
            .sum::<usize>();
        if bytes > BATCH_BYTES || !changes.windows(2).all(|pair| pair[0].key < pair[1].key) {
            return Err(ContentError::ProviderFailure {
                what: "merge record batch",
            });
        }
        self.work.batches += 1;
        self.work.changes += changes.len() as u64;
        let packed = self.rows.append_window(&changes, bytes, &mut self.left);
        if self.charged(packed)? {
            self.work.keys_read += changes.len() as u64;
            return Ok(EditRecordApply::Applied);
        }
        // Compare in place. Only a guard mismatch needs an owned copy.
        for (index, change) in changes.iter().enumerate() {
            let actual = self.lookup(&change.key);
            let expected = match &change.expected {
                EditRecordExpected::Missing => None,
                EditRecordExpected::ExactBytes(bytes) => Some(bytes.as_slice()),
            };
            if actual != expected {
                return Ok(EditRecordApply::NotApplied {
                    index,
                    key: change.key,
                    actual: actual.map(<[u8]>::to_vec),
                });
            }
        }
        for change in changes {
            let result = self
                .rows
                .put(change.key, change.value.as_deref(), &mut self.left);
            self.charged(result)?;
        }
        Ok(EditRecordApply::Applied)
    }

    fn release_prefix(&mut self, through: EditRecordKey) -> ContentResult<()> {
        self.check()?;
        self.rows.release_prefix(through, &mut self.left);
        Ok(())
    }

    fn release_kinds(&mut self, first: u32, last: u32) -> ContentResult<()> {
        self.check()?;
        self.rows.release(first, last, &mut self.left);
        Ok(())
    }

    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        self.check()?;
        let keys: Vec<_> = self
            .rows
            .iter_from(kind, after)
            .take(WINDOW)
            .map(|(key, _)| key)
            .collect();
        self.work.window_visited += keys.len() as u64;
        Ok(keys)
    }

    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<IndexedRecordPage>> {
        self.check()?;
        let mut page = Vec::new();
        let mut left = BATCH_BYTES;
        let mut ended = true;
        for (key, value) in self.rows.iter_from(kind, after) {
            self.work.window_visited += 1;
            if page.len() == WINDOW || value.len() > left {
                ended = false;
                break;
            }
            left -= value.len();
            page.push((key, value.to_vec()));
        }
        self.work.keys_read += page.len() as u64;
        self.work.buffer_hits += page.len() as u64;
        Ok(Some((page, ended)))
    }
}
