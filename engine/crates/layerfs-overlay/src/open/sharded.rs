//! Sharded in-memory kernel custody tables for concurrent read-side visits.
//!
//! Exclusive owner jobs hold the Workspace write lock and record undo entries
//! in [`ShardedUndo`], preserving exact job-level rollback. Concurrent read
//! visits hold the Workspace read lock and touch at most one shard lock at a
//! time, so no shard lock nesting or deadlock is possible.
use super::files::FileReferences;
use super::state::{KernelParent, KernelReference};
use crate::{KernelMount, OpenFile, OverlayError, OverlayResult, ReferenceKind};
use std::collections::{hash_map::Entry, HashMap};
use std::sync::Mutex;

const SHARDS: usize = 64;

#[inline]
fn shard_index(key: u64) -> usize {
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize
}

#[inline]
fn request_shard_index(mount: u64, request: i64) -> usize {
    let mixed = mount.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (request as u64);
    shard_index(mixed)
}

#[derive(Default)]
struct SerialShard {
    kernel: HashMap<u64, KernelReference>,
    parents: HashMap<u64, KernelParent>,
    custody: HashMap<i64, FileReferences>,
}

type FileEntry = (OpenFile, (u64, i64));

#[derive(Default)]
struct FileShard {
    owners: HashMap<u64, FileEntry>,
}

#[derive(Default)]
struct RequestShard {
    requests: HashMap<(u64, i64), u64>,
}

/// Undo journal recorded only during exclusive owner jobs.
#[derive(Default)]
pub(crate) struct ShardedUndo {
    kernel: Vec<(u64, Option<KernelReference>)>,
    parents: Vec<(u64, Option<KernelParent>)>,
    custody: Vec<(i64, Option<FileReferences>)>,
    file_owners: Vec<(u64, Option<FileEntry>)>,
    file_requests: Vec<((u64, i64), Option<u64>)>,
}

/// Single source of truth for kernel lookup, directory parent, open file, and
/// non-lookup file reference custody, sharded across 64 independent locks.
pub(crate) struct ShardedCustody {
    serials: [Mutex<SerialShard>; SHARDS],
    files: [Mutex<FileShard>; SHARDS],
    requests: [Mutex<RequestShard>; SHARDS],
}

impl Default for ShardedCustody {
    fn default() -> Self {
        Self {
            serials: std::array::from_fn(|_| Mutex::new(SerialShard::default())),
            files: std::array::from_fn(|_| Mutex::new(FileShard::default())),
            requests: std::array::from_fn(|_| Mutex::new(RequestShard::default())),
        }
    }
}

impl ShardedCustody {
    fn lock_serial(&self, serial: u64) -> std::sync::MutexGuard<'_, SerialShard> {
        self.serials[shard_index(serial)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn lock_file(&self, owner: u64) -> std::sync::MutexGuard<'_, FileShard> {
        self.files[shard_index(owner)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn lock_request(&self, mount: u64, request: i64) -> std::sync::MutexGuard<'_, RequestShard> {
        self.requests[request_shard_index(mount, request)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    // --- Concurrent read-lock operations (one shard lock at a time) ---

    pub fn has_kernel(&self, serial: u64) -> bool {
        self.lock_serial(serial).kernel.contains_key(&serial)
    }

    pub fn has_file(&self, mount_owner: u64, serial: u64, handle: u64) -> bool {
        self.lock_file(handle)
            .owners
            .get(&handle)
            .is_some_and(|(file, (held, _))| *held == mount_owner && file.serial == serial)
    }

    pub fn concurrent_add_lookup(
        &self,
        serial: u64,
        mint_owner: impl FnOnce() -> OverlayResult<u64>,
    ) -> OverlayResult<u64> {
        let mut shard = self.lock_serial(serial);
        let (owner, held) = match shard.kernel.get(&serial) {
            Some(row) => (row.owner, row.count),
            None => (mint_owner()?, 0),
        };
        let count = held
            .checked_add(1)
            .filter(|count| *count <= i64::MAX as u64)
            .ok_or(OverlayError::Invalid("kernel lookup overflow"))?;
        shard
            .kernel
            .insert(serial, KernelReference { owner, count });
        Ok(owner)
    }

    pub fn concurrent_set_parent(&self, mount_owner: u64, serial: u64, parent: u64, name: &[u8]) {
        let mut shard = self.lock_serial(serial);
        shard.parents.insert(
            serial,
            KernelParent {
                owner: mount_owner,
                parent,
                name: name.into(),
            },
        );
    }

    pub fn concurrent_retain_file(
        &self,
        identity: u64,
        mount_owner: u64,
        request: i64,
        serial: u64,
        writable: bool,
        owner: u64,
    ) -> OverlayResult<OpenFile> {
        let key = crate::db::integer(serial)?;
        let req_key = (mount_owner, request);
        {
            let mut reqs = self.lock_request(mount_owner, request);
            if reqs.requests.contains_key(&req_key) {
                return Err(OverlayError::Invalid("duplicate open request"));
            }
            reqs.requests.insert(req_key, owner);
        }
        let file = OpenFile {
            engine: identity,
            owner,
            serial,
            writable,
        };
        {
            let mut files = self.lock_file(owner);
            files.owners.insert(owner, (file, req_key));
        }
        let mut shard = self.lock_serial(serial);
        let mut refs = shard.custody.get(&key).copied().unwrap_or_default();
        if let Err(err) = refs.change(ReferenceKind::File, true) {
            drop(shard);
            self.lock_file(owner).owners.remove(&owner);
            self.lock_request(mount_owner, request)
                .requests
                .remove(&req_key);
            return Err(err);
        }
        shard.custody.insert(key, refs);
        Ok(file)
    }

    /// Closes a kernel file handle on an untouched, non-writeback, orphan-free
    /// Workspace. Validates ownership before any mutation.
    pub fn concurrent_close_kernel_file(
        &self,
        mount_owner: u64,
        serial: u64,
        handle: u64,
    ) -> OverlayResult<()> {
        let key = crate::db::integer(serial)?;
        let req_key = {
            let mut files = self.lock_file(handle);
            let matches = files
                .owners
                .get(&handle)
                .is_some_and(|(file, (held, _))| *held == mount_owner && file.serial == serial);
            if !matches {
                return Err(OverlayError::Stale);
            }
            let (_, req_key) = files.owners.remove(&handle).expect("checked present");
            req_key
        };
        self.lock_request(req_key.0, req_key.1)
            .requests
            .remove(&req_key);
        let mut shard = self.lock_serial(serial);
        let mut refs = shard.custody.get(&key).copied().unwrap_or_default();
        refs.change(ReferenceKind::File, false)?;
        if refs.total() == 0 {
            shard.custody.remove(&key);
            if !shard.kernel.contains_key(&serial) {
                shard.parents.remove(&serial);
            }
        } else {
            shard.custody.insert(key, refs);
        }
        Ok(())
    }

    /// Decrements a kernel lookup count on an untouched, non-writeback,
    /// orphan-free Workspace. Never mutates on error.
    pub fn concurrent_forget_owner(
        &self,
        mount: KernelMount,
        serial: u64,
        count: u64,
        expected_owner: Option<u64>,
    ) -> OverlayResult<()> {
        let key = crate::db::integer(serial)?;
        let mut shard = self.lock_serial(serial);
        let KernelReference { owner, count: held } =
            *shard.kernel.get(&serial).ok_or(OverlayError::Stale)?;
        if expected_owner.is_some_and(|expected| expected != owner) {
            return Err(OverlayError::Stale);
        }
        let next = held
            .checked_sub(count)
            .ok_or(OverlayError::Invalid("kernel lookup underflow"))?;
        let ended = next == 0 && serial != mount.root;
        if ended {
            shard.kernel.remove(&serial);
            if !shard.custody.contains_key(&key) {
                shard.parents.remove(&serial);
            }
        } else {
            shard
                .kernel
                .insert(serial, KernelReference { owner, count: next });
        }
        Ok(())
    }

    // --- Exclusive write-lock operations with undo journaling ---

    pub fn kernel_get(&self, serial: u64) -> Option<KernelReference> {
        self.lock_serial(serial).kernel.get(&serial).copied()
    }

    pub fn kernel_change<T>(
        &self,
        undo: &mut ShardedUndo,
        serial: u64,
        change: impl FnOnce(Option<&KernelReference>) -> OverlayResult<(Option<KernelReference>, T)>,
    ) -> OverlayResult<T> {
        let mut shard = self.lock_serial(serial);
        let (before, value) = match shard.kernel.entry(serial) {
            Entry::Vacant(place) => {
                let (row, value) = change(None)?;
                let Some(row) = row else { return Ok(value) };
                place.insert(row);
                (None, value)
            }
            Entry::Occupied(mut held) => {
                let (row, value) = change(Some(held.get()))?;
                let before = match row {
                    Some(row) => held.insert(row),
                    None => held.remove(),
                };
                (Some(before), value)
            }
        };
        undo.kernel.push((serial, before));
        Ok(value)
    }

    pub fn kernel_keys(&self) -> Vec<u64> {
        let mut out = Vec::new();
        for shard in &self.serials {
            let guard = shard.lock().unwrap_or_else(|e| e.into_inner());
            out.extend(guard.kernel.keys().copied());
        }
        out
    }

    pub fn kernel_len(&self) -> usize {
        self.serials
            .iter()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).kernel.len())
            .sum()
    }

    pub fn parent_get(&self, serial: u64) -> Option<KernelParent> {
        self.lock_serial(serial).parents.get(&serial).cloned()
    }

    pub fn parent_put(&self, undo: &mut ShardedUndo, serial: u64, value: KernelParent) {
        let before = self.lock_serial(serial).parents.insert(serial, value);
        undo.parents.push((serial, before));
    }

    pub fn parent_remove(&self, undo: &mut ShardedUndo, serial: u64) {
        if let Some(before) = self.lock_serial(serial).parents.remove(&serial) {
            undo.parents.push((serial, Some(before)));
        }
    }

    pub fn parent_keys_for_owner(&self, owner: u64) -> Vec<u64> {
        let mut out = Vec::new();
        for shard in &self.serials {
            let guard = shard.lock().unwrap_or_else(|e| e.into_inner());
            out.extend(
                guard
                    .parents
                    .iter()
                    .filter(|(_, row)| row.owner == owner)
                    .map(|(&k, _)| k),
            );
        }
        out
    }

    pub fn parent_len(&self) -> usize {
        self.serials
            .iter()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).parents.len())
            .sum()
    }

    pub fn custody_get(&self, serial: i64) -> Option<FileReferences> {
        self.lock_serial(serial as u64)
            .custody
            .get(&serial)
            .copied()
    }

    pub fn custody_contains(&self, serial: i64) -> bool {
        self.lock_serial(serial as u64)
            .custody
            .contains_key(&serial)
    }

    pub fn custody_put(&self, undo: &mut ShardedUndo, serial: i64, refs: FileReferences) {
        let before = self.lock_serial(serial as u64).custody.insert(serial, refs);
        undo.custody.push((serial, before));
    }

    pub fn custody_remove(&self, undo: &mut ShardedUndo, serial: i64) {
        if let Some(before) = self.lock_serial(serial as u64).custody.remove(&serial) {
            undo.custody.push((serial, Some(before)));
        }
    }

    pub fn references(&self, serial: i64) -> FileReferences {
        let shard = self.lock_serial(serial as u64);
        let mut refs = shard.custody.get(&serial).copied().unwrap_or_default();
        refs.lookups += u64::from(shard.kernel.contains_key(&(serial as u64)));
        refs
    }

    pub fn referenced_files(&self) -> u64 {
        let mut total = 0u64;
        for shard in &self.serials {
            let guard = shard.lock().unwrap_or_else(|e| e.into_inner());
            let lookups = &guard.kernel;
            let others = guard
                .custody
                .keys()
                .filter(|serial| !lookups.contains_key(&(**serial as u64)))
                .count();
            total += (lookups.len() + others) as u64;
        }
        total
    }

    pub fn file_insert(
        &self,
        undo: &mut ShardedUndo,
        owner: u64,
        request: (u64, i64),
        value: OpenFile,
        duplicate: &'static str,
    ) -> OverlayResult<()> {
        {
            let mut reqs = self.lock_request(request.0, request.1);
            if reqs.requests.contains_key(&request) {
                return Err(OverlayError::Invalid(duplicate));
            }
            let before = reqs.requests.insert(request, owner);
            undo.file_requests.push((request, before));
        }
        let before = self.lock_file(owner).owners.insert(owner, (value, request));
        undo.file_owners.push((owner, before));
        Ok(())
    }

    pub fn file_get(&self, owner: u64) -> Option<(OpenFile, (u64, i64))> {
        self.lock_file(owner).owners.get(&owner).copied()
    }

    pub fn file_retained(&self, request: (u64, i64)) -> Option<OpenFile> {
        let owner = *self
            .lock_request(request.0, request.1)
            .requests
            .get(&request)?;
        self.lock_file(owner)
            .owners
            .get(&owner)
            .map(|(value, _)| *value)
    }

    pub fn file_remove(
        &self,
        undo: &mut ShardedUndo,
        owner: u64,
        exact: impl FnOnce(&OpenFile) -> bool,
    ) -> OverlayResult<(u64, i64)> {
        let (before, request) = {
            let mut files = self.lock_file(owner);
            let (held, request) = *files.owners.get(&owner).ok_or(OverlayError::Stale)?;
            if !exact(&held) {
                return Err(OverlayError::Stale);
            }
            let before = files.owners.remove(&owner);
            (before, request)
        };
        undo.file_owners.push((owner, before));
        if let Some(before_req) = self
            .lock_request(request.0, request.1)
            .requests
            .remove(&request)
        {
            undo.file_requests.push((request, Some(before_req)));
        }
        Ok(request)
    }

    pub fn file_any_mount(&self, mount: u64) -> bool {
        for shard in &self.requests {
            let guard = shard.lock().unwrap_or_else(|e| e.into_inner());
            if guard.requests.keys().any(|(m, _)| *m == mount) {
                return true;
            }
        }
        false
    }

    pub fn file_len(&self) -> usize {
        self.files
            .iter()
            .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()).owners.len())
            .sum()
    }

    pub fn file_for_each(&self, mut f: impl FnMut(&OpenFile, (u64, i64))) {
        for shard in &self.files {
            let guard = shard.lock().unwrap_or_else(|e| e.into_inner());
            for (file, req) in guard.owners.values() {
                f(file, *req);
            }
        }
    }

    pub fn commit(&self, undo: &mut ShardedUndo) {
        undo.kernel.clear();
        undo.parents.clear();
        undo.custody.clear();
        undo.file_owners.clear();
        undo.file_requests.clear();
    }

    pub fn rollback(&self, undo: &mut ShardedUndo) {
        for (serial, before) in undo.kernel.drain(..).rev() {
            let mut shard = self.lock_serial(serial);
            match before {
                Some(row) => {
                    shard.kernel.insert(serial, row);
                }
                None => {
                    shard.kernel.remove(&serial);
                }
            }
        }
        for (serial, before) in undo.parents.drain(..).rev() {
            let mut shard = self.lock_serial(serial);
            match before {
                Some(row) => {
                    shard.parents.insert(serial, row);
                }
                None => {
                    shard.parents.remove(&serial);
                }
            }
        }
        for (serial, before) in undo.custody.drain(..).rev() {
            let mut shard = self.lock_serial(serial as u64);
            match before {
                Some(row) => {
                    shard.custody.insert(serial, row);
                }
                None => {
                    shard.custody.remove(&serial);
                }
            }
        }
        for (owner, before) in undo.file_owners.drain(..).rev() {
            let mut shard = self.lock_file(owner);
            match before {
                Some(row) => {
                    shard.owners.insert(owner, row);
                }
                None => {
                    shard.owners.remove(&owner);
                }
            }
        }
        for (req, before) in undo.file_requests.drain(..).rev() {
            let mut shard = self.lock_request(req.0, req.1);
            match before {
                Some(owner) => {
                    shard.requests.insert(req, owner);
                }
                None => {
                    shard.requests.remove(&req);
                }
            }
        }
    }
}
