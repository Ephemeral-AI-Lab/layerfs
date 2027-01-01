//! Merge build records (#355): one merge's working state, kept by the
//! process doing the merge and never sent to the Store.
//!
//! A merge's records start resident: while they take at most the budget
//! passed to [`MergeScratch::begin`] (`RESIDENT_BYTES` for merges), every
//! record is in memory in 64-key packed rows (`memory_rows.rs`), so reads,
//! guards and windows run no statement and touch no file (#364). A key or
//! key/value window seeks straight to the key asked for, and `entries_after`
//! answers key and value together in one call. Past the budget records move
//! to a private SQLite file of this one merge in the process's spill
//! directory ([`MergeScratch::local`], `merge_rows.rs`), created then, and
//! from then on guarded batches apply to a write-back buffer of at most
//! [`BUFFER_BYTES`]; a full buffer, and a `keys_after` window, flushes it to
//! the file in one local transaction. Point reads answer from the buffer
//! first, then from the file by its `(kind, key)` index; a key window is one
//! range of that index, and `entries_after` merges the buffer with ranges of
//! the file without a flush per window.
//!
//! The Store, its writer and its server see none of it: a merge's records
//! cost the Store no transaction on either engine. The file has no name and
//! one connection, which [`MergeRecords`] owns: dropping it (at `end`, at a
//! refusal, a panic or a kill) frees the file, so nothing needs removing.
//! Records are only ever used on the calling thread (`MergeRecords` is
//! `Send`, not `Sync`).

use crate::storage::spill::memory_rows::{Buffered, MemoryRows};
use crate::storage::spill::merge_rows::{self, Spill};
use layerfs_content::{
    ContentError, ContentResult, EditRecordApply, EditRecordChange, EditRecordExpected,
    EditRecordKey, IndexedEditBacking, IndexedRecordPage,
};
use layerfs_storage::port::PersistenceError;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Idle time after which a writable open of a SQLite Store removes merge
/// records an older process left in the Store file's `merge_*` tables, which
/// no merge writes any more; they go with the next Store format step.
pub const MERGE_LEASE: Duration = Duration::from_secs(600);
/// Keys one window or batch holds.
pub(crate) const WINDOW: usize = 64;
/// Key/value rows of one window (`entries_after` and the spill's range read).
pub(crate) type RecordRows = Vec<([u8; 32], Vec<u8>)>;
/// Value bytes one batch may write.
const BATCH_BYTES: usize = 64 * 1024;
/// Bytes of buffered changes, keys and values, after which a batch flushes.
/// It bounds both the buffer's memory and one flush's transaction.
pub const BUFFER_BYTES: usize = 256 * 1024;
/// Default bytes of records, keys and values, a merge keeps resident before
/// it moves them to its spill file (#355): merge callers pass it to
/// [`MergeScratch::begin`]; another caller passes its own budget.
pub const RESIDENT_BYTES: usize = 8 << 20;
/// Buffer bytes one change is charged besides its value.
const CHANGE_BYTES: usize = 48;

/// Work of one merge's records: jobs, and what its spill file cost.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MergeRecordsWork {
    /// Statements reading the spill file: point reads, key and key/value
    /// windows.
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
    /// Heap bytes reserved by `pending`'s packed vectors (vector
    /// capacities plus `rows`) when last sampled by `flush` or `end`, or
    /// now in the value `work` returns. A sample, not an unobserved
    /// between-call maximum; `add` keeps the largest reported sample.
    pub pending_allocated_bytes: u64,
    /// Time in the spill file's statements, its open included.
    pub spill_ns: u64,
    /// Steps of full table scans in the spill file's statements: 0 while
    /// each reads the `(kind, key)` index, as every one is written to.
    pub spill_scan_steps: u64,
    /// Sorts in those statements: 0 while the index gives key order.
    pub spill_sorts: u64,
    /// Automatic indexes those statements built: 0 likewise.
    pub spill_auto_indexes: u64,
    /// Memory slots `keys_after` and `entries_after` stepped over: a
    /// resident cursor window's slots, or after spill the buffer slots
    /// its page snapshot visited (never keys before `after`).
    pub window_visited: u64,
    /// File rows collected into `entries_after` file chunks from the spill
    /// file (rows a buffer value or tombstone replaces come from the buffer
    /// and are not collected from the file).
    pub spill_rows_read: u64,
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
        self.pending_allocated_bytes = self
            .pending_allocated_bytes
            .max(other.pending_allocated_bytes);
        self.spill_ns += other.spill_ns;
        self.spill_scan_steps += other.spill_scan_steps;
        self.spill_sorts += other.spill_sorts;
        self.spill_auto_indexes += other.spill_auto_indexes;
        self.window_visited += other.window_visited;
        self.spill_rows_read += other.spill_rows_read;
    }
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
            merge_rows::sweep(directory);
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
    /// scratch's folder, one private file per Save (`packs.rs`); `None`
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
        Some(Arc::new(crate::storage::spill::packs::PackSpillFolder {
            directory,
            process_bytes,
        }))
    }

    /// One merge's records, resident until their charged bytes pass
    /// `resident_bytes` (keys and values plus `CHANGE_BYTES` per record);
    /// merges pass `RESIDENT_BYTES`. A budget of 0 spills the first non-empty
    /// batch to the spill file at once.
    pub fn begin(&self, resident_bytes: usize) -> MergeRecords {
        MergeRecords {
            directory: self.directory.clone(),
            spill: None,
            failure: None,
            work: MergeRecordsWork::default(),
            pending: MemoryRows::default(),
            resident_bytes,
            pending_bytes: 0,
            resident: true,
        }
    }
}

/// One merge's records. A first failure ends every later call; the caller
/// reads it with [`MergeRecords::failure`] and calls [`MergeRecords::end`].
/// While resident, a window seeks `pending` from `after` and adds the slots
/// its cursor visited to `window_visited`, so reading a window never rescans
/// the keys before it.
pub struct MergeRecords {
    directory: Result<Arc<Path>, Arc<str>>,
    /// The spill file, once the records passed the resident bound.
    spill: Option<Spill>,
    failure: Option<PersistenceError>,
    work: MergeRecordsWork,
    /// While resident, every record; after a spill, changes not yet in the
    /// file (a value, or a tombstone for a deletion) in 64-key packed rows.
    pending: MemoryRows,
    /// The resident budget `begin` was given.
    resident_bytes: usize,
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

    /// Jobs so far, what the spill file cost and `pending`'s sampled bytes.
    pub fn work(&self) -> MergeRecordsWork {
        let mut work = self.work;
        work.pending_allocated_bytes = self.pending.allocated_bytes() as u64;
        work
    }

    /// Ends the merge: its records and its spill file go with it. Returns
    /// the merge's work.
    pub fn end(mut self) -> MergeRecordsWork {
        self.work.pending_allocated_bytes = self.pending.allocated_bytes() as u64;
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
                Buffered::Live(value) => out[index] = Some(value.to_vec()),
                Buffered::Deleted => out[index] = None,
                Buffered::Absent => missed.push(index),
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
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> Result<Vec<[u8; 32]>, PersistenceError> {
        if self.resident {
            // The window the statement would answer, sought from `after`.
            let mut iter = self.pending.iter_from(kind, after);
            let mut keys = Vec::with_capacity(WINDOW);
            while keys.len() < WINDOW {
                match iter.next() {
                    Some((key, _)) => keys.push(key.key),
                    None => break,
                }
            }
            self.work.window_visited += iter.visited();
            return Ok(keys);
        }
        self.flush()?;
        let bound: &[u8] = match &after {
            Some(after) => after,
            None => &[],
        };
        let keys = self.spilled(|spill| spill.keys(kind, bound))?;
        self.work.reads += 1;
        Ok(keys)
    }

    /// At most [`WINDOW`] `(key, value)` rows of `kind` strictly after `after`,
    /// within one 64 KiB value budget (the first row is always included), and
    /// whether none follow (`IndexedRecordPage`'s end flag).
    fn entries(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> Result<IndexedRecordPage, PersistenceError> {
        if self.resident {
            let mut out: RecordRows = Vec::new();
            let mut bytes = 0usize;
            let mut more = false;
            let mut iter = self.pending.iter_from(kind, after);
            for (key, value) in iter.by_ref() {
                let Some(value) = value else { continue };
                if !push_page(&mut out, &mut bytes, key.key, value) {
                    more = true;
                    break;
                }
            }
            self.work.window_visited += iter.visited();
            self.work.keys_read += out.len() as u64;
            self.work.buffer_hits += out.len() as u64;
            return Ok((out, !more));
        }

        // Snapshot the write-back buffer (at most BUFFER_BYTES), then merge it
        // with bounded ranges of the file without flushing. File rows whose
        // key `buf` holds are left to `buf` (so tombstones and replacements
        // never count a stale file value against the page budget); each file
        // chunk collects at most the rows and value bytes left in this page,
        // and `limit_key` stops `buf` merging only at that uncollected file row.
        let mut buf = Vec::new();
        let mut snapshot = self.pending.iter_from(kind, after);
        for (key, value) in snapshot.by_ref() {
            buf.push((key.key, value.map(|bytes| bytes.to_vec())));
        }
        let snapshot_visited = snapshot.visited();
        let in_buffer = |key: &[u8]| {
            buf.binary_search_by(|(bk, _)| bk.as_slice().cmp(key))
                .is_ok()
        };

        let mut buf_i = 0usize;
        let mut from_buffer = 0usize;
        let mut out: RecordRows = Vec::new();
        let mut bytes = 0usize;
        let mut file_rows: RecordRows = Vec::new();
        let mut file_i = 0usize;
        let mut file_done = false;
        let mut limit_key: Option<[u8; 32]> = None;
        let mut file_bound: Vec<u8> = after.map_or_else(Vec::new, |a| a.to_vec());

        loop {
            if out.len() == WINDOW {
                break;
            }
            if file_i == file_rows.len() && !file_done {
                if let Some((last, _)) = file_rows.last() {
                    file_bound = last.to_vec();
                }
                let max_rows = WINDOW - out.len();
                let byte_budget = BATCH_BYTES - bytes;
                let (fetched, stopped_at, exhausted) = self.spilled(|spill| {
                    spill.entries(kind, &file_bound, max_rows, byte_budget, in_buffer)
                })?;
                self.work.reads += 1;
                self.work.spill_rows_read += fetched.len() as u64;
                file_done = exhausted;
                limit_key = if exhausted { None } else { stopped_at };
                file_rows = fetched;
                file_i = 0;
            }
            if file_rows.get(file_i).is_none() && !file_done {
                // The file chunk stopped at an uncollected live file row
                // `limit_key` (row-window peek or value budget). Buffer keys
                // strictly before `limit_key` still merge below; this page ends
                // before `limit_key` with `more = true` once they are emitted.
                let before_limit = matches!(
                    (buf.get(buf_i), limit_key.as_ref()),
                    (Some((bk, _)), Some(lk)) if bk.as_slice() < lk.as_slice(),
                );
                if !before_limit {
                    break;
                }
            }
            match (buf.get(buf_i), file_rows.get(file_i)) {
                (None, None) => break,
                (Some((bk, bv)), None) => {
                    if let Some(bv) = bv {
                        if !push_page(&mut out, &mut bytes, *bk, bv) {
                            break;
                        }
                        from_buffer += 1;
                    }
                    buf_i += 1;
                }
                (None, Some((fk, fv))) => {
                    if !push_page(&mut out, &mut bytes, *fk, fv) {
                        break;
                    }
                    file_i += 1;
                }
                (Some((bk, bv)), Some((fk, fv))) => match bk.cmp(fk) {
                    std::cmp::Ordering::Less => {
                        if let Some(bv) = bv {
                            if !push_page(&mut out, &mut bytes, *bk, bv) {
                                break;
                            }
                            from_buffer += 1;
                        }
                        buf_i += 1;
                    }
                    std::cmp::Ordering::Greater => {
                        if !push_page(&mut out, &mut bytes, *fk, fv) {
                            break;
                        }
                        file_i += 1;
                    }
                    std::cmp::Ordering::Equal => {
                        if let Some(bv) = bv {
                            if !push_page(&mut out, &mut bytes, *bk, bv) {
                                break;
                            }
                            from_buffer += 1;
                        }
                        buf_i += 1;
                        file_i += 1;
                    }
                },
            }
        }
        // Indices above advance only past rows consumed into this page, so any
        // remaining live row after `last(out)` is one of: an unconsumed
        // `file_rows` row, the peeked/budget `limit_key` live file row, or an
        // unconsumed live `buf` value (tombstones `None` emit no row).
        let last_out = out.last().map(|(k, _)| *k);
        let more_file = file_i < file_rows.len() || limit_key.is_some();
        let more_buf = buf[buf_i..]
            .iter()
            .any(|(bk, bv)| bv.is_some() && last_out.is_none_or(|ok| *bk > ok));
        let more = more_file || more_buf;
        self.work.window_visited += snapshot_visited;
        self.work.keys_read += out.len() as u64;
        self.work.buffer_hits += from_buffer as u64;
        Ok((out, !more))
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
        let keep_tombstone = !self.resident;
        for change in changes {
            let bytes = if keep_tombstone || change.value.is_some() {
                CHANGE_BYTES + change.value.as_ref().map_or(0, Vec::len)
            } else {
                0
            };
            let old = self.pending.put(change.key, change.value, keep_tombstone);
            if let Some(old_len) = old {
                self.pending_bytes -= CHANGE_BYTES + old_len;
            }
            self.pending_bytes += bytes;
        }
        if !self.pending.is_empty()
            && self.pending_bytes
                >= if self.resident {
                    self.resident_bytes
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
        self.work.pending_allocated_bytes = self.pending.allocated_bytes() as u64;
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

fn page_fits(len: usize, bytes: usize, next: usize) -> bool {
    len < WINDOW && (len == 0 || bytes.saturating_add(next) <= BATCH_BYTES)
}

/// Pushes `(key, value)` onto `page` unless it is already full; answers false
/// when the row did not fit so the caller stops with `more` set.
fn push_page(out: &mut RecordRows, bytes: &mut usize, key: [u8; 32], value: &[u8]) -> bool {
    if !page_fits(out.len(), *bytes, value.len()) {
        return false;
    }
    *bytes += value.len();
    out.push((key, value.to_vec()));
    true
}

fn refused() -> ContentError {
    ContentError::ProviderFailure {
        what: "merge records",
    }
}

impl IndexedEditBacking for MergeRecords {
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

    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        self.job(|records| records.keys(kind, after))
    }

    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<IndexedRecordPage>> {
        self.job(|records| records.entries(kind, after).map(Some))
    }
}
