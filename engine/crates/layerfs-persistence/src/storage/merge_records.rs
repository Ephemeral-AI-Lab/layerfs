//! Merge build records (#355): one merge's working state, kept by the
//! process doing the merge and never sent to the Store.
//!
//! A merge's records start resident: while they take at most
//! [`RESIDENT_BYTES`], every record is in memory, so reads, guards and key
//! windows run no statement and touch no file (#364). Past that bound they
//! move to a private SQLite file of this one merge in the process's spill
//! directory ([`MergeScratch::local`], `merge_spill.rs`), created then, and
//! from then on guarded batches apply to a write-back buffer of at most
//! [`BUFFER_BYTES`]; a full buffer, and every key enumeration, flushes it to
//! the file in one local transaction. Reads answer from the buffer first,
//! then from the file by its `(kind, key)` index, and a key window is one range of it.
//!
//! The Store, its writer and its server see none of it: a merge's records
//! cost the Store no transaction on either engine. The file has no name and
//! one connection, which [`MergeRecords`] owns: dropping it (at `end`, at a
//! refusal, a panic or a kill) frees the file, so nothing needs removing.
//! Records are only ever used on the calling thread (`MergeRecords` is
//! `Send`, not `Sync`).

use crate::storage::merge_spill::{self, Spill};
use layerfs_content::{
    ContentError, ContentResult, EditRecordApply, EditRecordChange, EditRecordExpected,
    EditRecordKey, IndexedEditBacking,
};
use layerfs_storage::port::PersistenceError;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Idle time after which a writable open of a SQLite Store removes merge
/// records an older process left in the Store file's `merge_*` tables, which
/// no merge writes any more; they go with the next Store format step.
pub const MERGE_LEASE: Duration = Duration::from_secs(600);
/// Keys one window or batch holds.
pub(crate) const WINDOW: usize = 64;
/// Value bytes one batch may write.
const BATCH_BYTES: usize = 64 * 1024;
/// Bytes of buffered changes, keys and values, after which a batch flushes.
/// It bounds both the buffer's memory and one flush's transaction.
pub const BUFFER_BYTES: usize = 256 * 1024;
/// Bytes of records, keys and values, a merge keeps resident before it moves
/// them to its spill file: the bound a merge's own held state has (#355).
pub const RESIDENT_BYTES: usize = 8 << 20;
/// Buffer bytes one change is charged besides its value.
const CHANGE_BYTES: usize = 48;

/// Work of one merge's records: jobs, and what its spill file cost.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MergeRecordsWork {
    /// Statements reading the spill file: point reads and key windows.
    pub reads: u64,
    /// Keys asked by reads, answered from the buffer or the file.
    pub keys_read: u64,
    /// Of those, keys the buffer answered.
    pub buffer_hits: u64,
    /// Guarded batches.
    pub batches: u64,
    /// Changes those batches carried.
    pub changes: u64,
    /// Buffer flushes (each one local transaction on the spill file).
    pub flushes: u64,
    /// Merges that passed the resident bound and opened a spill file.
    pub spills: u64,
    /// The largest spill file, in bytes: the disk a merge held at its peak.
    pub spill_peak_bytes: u64,
    /// Time in the spill file's statements, its open included.
    pub spill_ns: u64,
    /// Steps of full table scans in the spill file's statements: 0 while
    /// each reads the `(kind, key)` index, as every one is written to.
    pub spill_scan_steps: u64,
    /// Sorts in those statements: 0 while the index gives key order.
    pub spill_sorts: u64,
    /// Automatic indexes those statements built: 0 likewise.
    pub spill_auto_indexes: u64,
}

impl MergeRecordsWork {
    /// Adds another merge's work.
    pub fn add(&mut self, other: Self) {
        self.reads += other.reads;
        self.keys_read += other.keys_read;
        self.buffer_hits += other.buffer_hits;
        self.batches += other.batches;
        self.changes += other.changes;
        self.flushes += other.flushes;
        self.spills += other.spills;
        self.spill_peak_bytes = self.spill_peak_bytes.max(other.spill_peak_bytes);
        self.spill_ns += other.spill_ns;
        self.spill_scan_steps += other.spill_scan_steps;
        self.spill_sorts += other.spill_sorts;
        self.spill_auto_indexes += other.spill_auto_indexes;
    }
}

/// A key window: keys after a bound, or every key but one.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Window {
    After,
    Excluding,
}

/// Where one process's merges spill past the resident bound: a local,
/// disk-backed directory, the folder of the process's overlay template
/// (the host worker's and SDK's private folder, a Sandbox daemon's
/// `overlay/`). Without one ([`Default`]), or with a directory that is not
/// on a local disk filesystem (tmpfs, for one), merges that stay resident
/// run as before and a merge past the bound is refused, naming why.
#[derive(Clone)]
pub struct MergeScratch {
    directory: Result<Arc<Path>, Arc<str>>,
}

impl Default for MergeScratch {
    fn default() -> Self {
        Self {
            directory: Err(
                "Unavailable: this Store was opened without a merge spill directory, \
                 so a merge past its resident bound cannot run"
                    .into(),
            ),
        }
    }
}

impl MergeScratch {
    /// Merges that spill into `directory`, which must be on a local disk
    /// filesystem ([`crate::local_filesystem`]); one that is not is never
    /// used, and a merge that would spill there is refused. It removes no
    /// name: see [`MergeScratch::sweep`].
    pub fn local(directory: PathBuf) -> Self {
        match crate::storage::local_disk::local_filesystem(&directory) {
            Ok(_) => Self {
                directory: Ok(directory.into()),
            },
            Err(reason) => Self {
                directory: Err(format!(
                    "Unsupported: the merge spill directory {} {reason}; a merge past \
                     {} MiB of records spills only to a local disk, never to tmpfs",
                    directory.display(),
                    RESIDENT_BYTES >> 20,
                )
                .into()),
            },
        }
    }

    /// Removes the names of spill files a process killed between a spill's
    /// create and its unlink left in this scratch's directory. Only a folder
    /// that outlives its process needs it (a Sandbox daemon's `overlay/`):
    /// the daemon calls it once as it assembles, before any merge runs, so it
    /// never meets a name of a merge in flight. A scratch with no usable
    /// directory removes nothing.
    pub fn sweep(&self) {
        if let Ok(directory) = &self.directory {
            merge_spill::sweep(directory);
        }
    }

    /// The spill directory, when merges may spill: `None` when none was
    /// given or the one given was refused at assembly (missing, or not on a
    /// local disk), so a merge past its bound is refused. What
    /// `Store::merge_spill_directory` reports.
    pub fn directory(&self) -> Option<&Path> {
        self.directory.as_deref().ok()
    }

    /// Where a Save spills the packs it drops from memory (#414): this
    /// scratch's folder, one private file per Save (`pack_spill.rs`); `None`
    /// without a usable folder, so a Save keeps no pack past memory.
    pub fn pack_spills(&self) -> Option<Arc<dyn layerfs_storage::port::PackSpills>> {
        self.pack_spills_within(layerfs_storage::policy::SPILL_PROCESS_BYTES)
    }

    /// [`Self::pack_spills`], with Saves spilling only while every pack
    /// spill in the process holds at most `process_bytes` of the budget
    /// (`SPILL_PROCESS_BYTES` there).
    pub(crate) fn pack_spills_within(
        &self,
        process_bytes: usize,
    ) -> Option<Arc<dyn layerfs_storage::port::PackSpills>> {
        let directory = self.directory.as_ref().ok()?.clone();
        Some(Arc::new(crate::storage::pack_spill::PackSpillFolder {
            directory,
            process_bytes,
        }))
    }

    /// One merge's records, resident until they pass the bound.
    pub fn begin(&self) -> MergeRecords {
        MergeRecords {
            directory: self.directory.clone(),
            spill: None,
            failure: None,
            work: MergeRecordsWork::default(),
            pending: BTreeMap::new(),
            pending_bytes: 0,
            resident: true,
        }
    }
}

/// One merge's records. A first failure ends every later call; the caller
/// reads it with [`MergeRecords::failure`] and calls [`MergeRecords::end`].
pub struct MergeRecords {
    directory: Result<Arc<Path>, Arc<str>>,
    /// The spill file, once the records passed the resident bound.
    spill: Option<Spill>,
    failure: Option<PersistenceError>,
    work: MergeRecordsWork,
    /// Changes not yet in the file: a value, or `None` for a deletion.
    pending: BTreeMap<EditRecordKey, Option<Vec<u8>>>,
    pending_bytes: usize,
    /// True while no record was written to the file: `pending` then holds
    /// every record, and a key it lacks is absent.
    resident: bool,
}

impl MergeRecords {
    /// The first failure of a call, when one failed.
    pub fn failure(&self) -> Option<&PersistenceError> {
        self.failure.as_ref()
    }

    /// Jobs so far and what the spill file cost.
    pub fn work(&self) -> MergeRecordsWork {
        self.work
    }

    /// Ends the merge: its records and its spill file go with it. Returns
    /// the merge's work.
    pub fn end(self) -> MergeRecordsWork {
        self.work
    }

    /// Runs one job, ending this merge's calls at its first failure. A
    /// failed spill statement leaves the file undefined: it is never used
    /// again.
    fn job<T>(
        &mut self,
        body: impl FnOnce(&mut Self) -> Result<T, PersistenceError>,
    ) -> ContentResult<T> {
        if self.failure.is_some() {
            return Err(refused());
        }
        body(self).map_err(|error| {
            self.failure = Some(error);
            refused()
        })
    }

    /// Runs `body` on the spill file, timing it.
    fn spilled<T>(
        &mut self,
        body: impl FnOnce(&mut Spill) -> Result<T, PersistenceError>,
    ) -> Result<T, PersistenceError> {
        let start = Instant::now();
        let spill = self.spill.as_mut().ok_or(PersistenceError::Malformed)?;
        let result = body(spill);
        let [scans, sorts, automatic] = spill.take_plan();
        self.work.spill_ns += start.elapsed().as_nanos() as u64;
        self.work.spill_scan_steps += scans;
        self.work.spill_sorts += sorts;
        self.work.spill_auto_indexes += automatic;
        result
    }

    /// Values of at most [`WINDOW`] keys: the buffer's, else the file's.
    fn values(&mut self, keys: &[EditRecordKey]) -> Result<Vec<Option<Vec<u8>>>, PersistenceError> {
        let mut out = vec![None; keys.len()];
        let mut missed = Vec::new();
        for (index, key) in keys.iter().enumerate() {
            match self.pending.get(key) {
                Some(value) => out[index] = value.clone(),
                None => missed.push(index),
            }
        }
        self.work.keys_read += keys.len() as u64;
        self.work.buffer_hits += (keys.len() - missed.len()) as u64;
        if self.resident {
            return Ok(out);
        }
        for index in missed {
            out[index] = self.spilled(|spill| spill.get(&keys[index]))?;
            self.work.reads += 1;
        }
        Ok(out)
    }

    fn keys(
        &mut self,
        window: Window,
        kind: u32,
        bound: &[u8],
    ) -> Result<Vec<[u8; 32]>, PersistenceError> {
        if self.resident {
            // The window the statement would answer, from the records held.
            let first = EditRecordKey { kind, key: [0; 32] };
            return Ok(self
                .pending
                .range(first..)
                .take_while(|(key, _)| key.kind == kind)
                .map(|(key, _)| key.key)
                .filter(|key| match window {
                    Window::Excluding => key.as_slice() != bound,
                    Window::After => key.as_slice() > bound,
                })
                .take(WINDOW)
                .collect());
        }
        self.flush()?;
        let keys = self.spilled(|spill| spill.keys(window, kind, bound))?;
        self.work.reads += 1;
        Ok(keys)
    }

    /// Checks every guard against the buffer and the file, then applies the
    /// batch to the buffer; flushes once the buffer is full.
    fn apply_buffered(
        &mut self,
        changes: Vec<EditRecordChange>,
    ) -> Result<EditRecordApply, PersistenceError> {
        self.work.batches += 1;
        self.work.changes += changes.len() as u64;
        let keys: Vec<EditRecordKey> = changes.iter().map(|change| change.key).collect();
        let mut actual = Vec::with_capacity(keys.len());
        for window in keys.chunks(WINDOW) {
            actual.extend(self.values(window)?);
        }
        for (index, (change, actual)) in changes.iter().zip(actual).enumerate() {
            let matches = match (&change.expected, &actual) {
                (EditRecordExpected::Missing, None) => true,
                (EditRecordExpected::ExactBytes(expected), Some(actual)) => expected == actual,
                _ => false,
            };
            if !matches {
                return Ok(EditRecordApply::NotApplied {
                    index,
                    key: change.key,
                    actual,
                });
            }
        }
        for change in changes {
            let bytes = CHANGE_BYTES + change.value.as_ref().map_or(0, Vec::len);
            let old = if self.resident && change.value.is_none() {
                // Nothing is in the file to delete: the record just goes.
                self.pending.remove(&change.key)
            } else {
                self.pending_bytes += bytes;
                self.pending.insert(change.key, change.value)
            };
            if let Some(old) = old {
                self.pending_bytes -= CHANGE_BYTES + old.map_or(0, |value| value.len());
            }
        }
        if self.pending_bytes
            >= if self.resident {
                RESIDENT_BYTES
            } else {
                BUFFER_BYTES
            }
        {
            self.resident = false;
            self.flush()?;
        }
        Ok(EditRecordApply::Applied)
    }

    /// Writes the buffer to the spill file in one local transaction,
    /// creating the file at the first flush.
    fn flush(&mut self) -> Result<(), PersistenceError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.spill.is_none() {
            let directory = self
                .directory
                .clone()
                .map_err(|reason| PersistenceError::Refused {
                    status: reason.to_string(),
                })?;
            let start = Instant::now();
            let opened = Spill::open(&directory);
            self.work.spill_ns += start.elapsed().as_nanos() as u64;
            self.spill = Some(opened?);
            self.work.spills += 1;
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        let bytes = self.spilled(|spill| {
            spill.flush(&pending)?;
            spill.bytes()
        })?;
        self.work.flushes += 1;
        self.work.spill_peak_bytes = self.work.spill_peak_bytes.max(bytes);
        Ok(())
    }
}

fn refused() -> ContentError {
    ContentError::ProviderFailure {
        what: "merge records",
    }
}

impl IndexedEditBacking for MergeRecords {
    fn contains(&mut self, key: EditRecordKey) -> ContentResult<bool> {
        self.job(|records| Ok(records.values(&[key])?[0].is_some()))
    }

    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.job(|records| Ok(records.values(&[key])?.remove(0)))
    }

    fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        if keys.len() > WINDOW {
            return Err(ContentError::ProviderFailure {
                what: "merge record window",
            });
        }
        self.job(|records| records.values(keys))
    }

    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        let sorted = changes.windows(2).all(|pair| pair[0].key < pair[1].key);
        let bytes: usize = changes
            .iter()
            .map(|change| change.value.as_ref().map_or(0, Vec::len))
            .sum();
        if !sorted || bytes > BATCH_BYTES {
            return Err(ContentError::ProviderFailure {
                what: "merge record batch",
            });
        }
        self.job(|records| records.apply_buffered(changes))
    }

    fn first_keys(
        &mut self,
        kind: u32,
        excluded: Option<[u8; 32]>,
    ) -> ContentResult<Vec<[u8; 32]>> {
        self.job(|records| match excluded {
            Some(root) => records.keys(Window::Excluding, kind, &root),
            None => records.keys(Window::After, kind, &[]),
        })
    }

    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        self.job(|records| match after {
            Some(after) => records.keys(Window::After, kind, &after),
            None => records.keys(Window::After, kind, &[]),
        })
    }
}
