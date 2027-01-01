//! Bounded snapshot-scoped caches shared across verification readers and CPU workers.
//!
//! Lifetime is strictly a single consistent read-only verification snapshot:
//! dropped as soon as `with_readers` returns. Nothing is cached across calls.
use layerfs_content::ObjectId;
use layerfs_storage::{location::PackDomain, port::PersistedPack};
use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex},
};

/// Total entries held in the shared two-generation snapshot locator cache (~2 MiB):
/// split evenly between domain-0 metadata and domain-1 payload so bulk payload
/// scans cannot evict hot ExtentLeaf/FileState/InodeLeaf/DirectoryLeaf locators.
pub(in crate::diagnostic) const SHARED_META_LOCATORS: usize = 8 * 1024;
pub(in crate::diagnostic) const SHARED_DATA_LOCATORS: usize = 8 * 1024;
const META_LOCATOR_GENERATION: usize = SHARED_META_LOCATORS / 2;
const DATA_LOCATOR_GENERATION: usize = SHARED_DATA_LOCATORS / 2;

/// Total byte budget for the shared two-generation snapshot pack cache (64 MiB):
/// 16 MiB pinned lane for small domain-0 metadata packs so bulk data scans
/// cannot evict hot tree/index packs, and 48 MiB for domain-1 data packs.
pub(in crate::diagnostic) const SHARED_META_PACK_BYTES: usize = 16 * 1024 * 1024;
pub(in crate::diagnostic) const SHARED_DATA_PACK_BYTES: usize = 48 * 1024 * 1024;

/// Byte-in-flight pipeline budget across queued, fetching, checking and buffered windows.
pub(in crate::diagnostic) const IN_FLIGHT_BYTES: usize = 64 * 1024 * 1024;
pub(in crate::diagnostic) const MAX_IN_FLIGHT_WINDOWS: usize = 16;

/// Bounded two-generation snapshot cache for decoded inode values (~2.5 MiB total
/// at 73 bytes/value) shared across all PG readers and CPU workers so `ahead=0`
/// project checks do not repeat the same block query across 4 connections.
pub(in crate::diagnostic) const SHARED_INODE_VALUES: usize = 32 * 1024;
const INODE_VALUE_GENERATION: usize = SHARED_INODE_VALUES / 2;

#[derive(Clone)]
pub(in crate::diagnostic) struct SharedValues {
    inner: Arc<Mutex<GenMap<u32, [u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]>>>,
}

impl Default for SharedValues {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(GenMap::new(INODE_VALUE_GENERATION))),
        }
    }
}

impl SharedValues {
    pub fn get(
        &self,
        ordinal: u32,
    ) -> Option<[u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES]> {
        self.inner.lock().ok()?.get(&ordinal)
    }

    pub fn insert_rows(
        &self,
        rows: impl IntoIterator<Item = (u32, [u8; layerfs_content::inode_leaf::INODE_VALUE_BYTES])>,
    ) {
        if let Ok(mut map) = self.inner.lock() {
            for (ordinal, value) in rows {
                map.insert(ordinal, value);
            }
        }
    }
}

/// Bounded CPU check worker count (no extra crate dependency).
pub(crate) fn cpu_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 8)
}

#[derive(Clone)]
pub(in crate::diagnostic) struct SharedLocator<T: Clone> {
    meta: Arc<Mutex<GenMap<ObjectId, T>>>,
    data: Arc<Mutex<GenMap<ObjectId, T>>>,
}

struct GenMap<K, V> {
    young: HashMap<K, V>,
    old: HashMap<K, V>,
    limit: usize,
}

impl<K: Eq + std::hash::Hash, V: Clone> GenMap<K, V> {
    fn new(limit: usize) -> Self {
        Self {
            young: HashMap::new(),
            old: HashMap::new(),
            limit,
        }
    }

    fn get(&self, key: &K) -> Option<V> {
        self.young.get(key).or_else(|| self.old.get(key)).cloned()
    }

    fn insert(&mut self, key: K, value: V) {
        if let Some(slot) = self.old.get_mut(&key) {
            *slot = value;
            return;
        }
        if !self.young.contains_key(&key) && self.young.len() >= self.limit {
            self.old = std::mem::take(&mut self.young);
        }
        self.young.insert(key, value);
    }
}

impl<T: Clone> Default for SharedLocator<T> {
    fn default() -> Self {
        Self {
            meta: Arc::new(Mutex::new(GenMap::new(META_LOCATOR_GENERATION))),
            data: Arc::new(Mutex::new(GenMap::new(DATA_LOCATOR_GENERATION))),
        }
    }
}

impl<T: Clone> SharedLocator<T> {
    pub fn get(&self, id: &ObjectId) -> Option<T> {
        if let Ok(meta) = self.meta.lock() {
            if let Some(hit) = meta.get(id) {
                return Some(hit);
            }
        }
        self.data.lock().ok()?.get(id)
    }

    pub fn insert_batch(
        &self,
        entries: impl IntoIterator<Item = (ObjectId, T)>,
        is_meta: impl Fn(&T) -> bool,
    ) {
        let mut meta_items = Vec::new();
        let mut data_items = Vec::new();
        for (id, value) in entries {
            if is_meta(&value) {
                meta_items.push((id, value));
            } else {
                data_items.push((id, value));
            }
        }
        if !meta_items.is_empty() {
            if let Ok(mut map) = self.meta.lock() {
                for (id, value) in meta_items {
                    map.insert(id, value);
                }
            }
        }
        if !data_items.is_empty() {
            if let Ok(mut map) = self.data.lock() {
                for (id, value) in data_items {
                    map.insert(id, value);
                }
            }
        }
    }
}

struct PackLane {
    young: HashMap<i64, Arc<PersistedPack>>,
    old: HashMap<i64, Arc<PersistedPack>>,
    young_bytes: usize,
    gen_limit: usize,
}

impl PackLane {
    fn new(limit: usize) -> Self {
        Self {
            young: HashMap::new(),
            old: HashMap::new(),
            young_bytes: 0,
            gen_limit: limit / 2,
        }
    }

    fn get(&self, pack_id: i64) -> Option<Arc<PersistedPack>> {
        self.young
            .get(&pack_id)
            .or_else(|| self.old.get(&pack_id))
            .cloned()
    }

    fn insert(&mut self, pack_id: i64, pack: Arc<PersistedPack>) {
        let len = pack.info().length;
        // Skip oversized packs larger than one generation so they cannot flush
        // the whole lane; the active window still holds them directly.
        if len > self.gen_limit {
            return;
        }
        if self.young.contains_key(&pack_id) || self.old.contains_key(&pack_id) {
            return;
        }
        if self.young_bytes.saturating_add(len) > self.gen_limit {
            self.old = std::mem::take(&mut self.young);
            self.young_bytes = 0;
        }
        self.young_bytes = self.young_bytes.saturating_add(len);
        self.young.insert(pack_id, pack);
    }
}

#[derive(Clone)]
pub(in crate::diagnostic) struct SharedPacks {
    meta: Arc<Mutex<PackLane>>,
    data: Arc<Mutex<PackLane>>,
}

impl Default for SharedPacks {
    fn default() -> Self {
        Self {
            meta: Arc::new(Mutex::new(PackLane::new(SHARED_META_PACK_BYTES))),
            data: Arc::new(Mutex::new(PackLane::new(SHARED_DATA_PACK_BYTES))),
        }
    }
}

impl SharedPacks {
    pub fn get(&self, pack_id: i64) -> Option<Arc<PersistedPack>> {
        if let Ok(meta) = self.meta.lock() {
            if let Some(pack) = meta.get(pack_id) {
                return Some(pack);
            }
        }
        self.data.lock().ok()?.get(pack_id)
    }

    pub fn insert(&self, pack: Arc<PersistedPack>) {
        let info = pack.info();
        let lane = match info.domain {
            PackDomain::Metadata => &self.meta,
            PackDomain::Payload => &self.data,
        };
        if let Ok(mut lane) = lane.lock() {
            lane.insert(info.pack_id, pack);
        }
    }
}

/// Per-audit bounded snapshot context (locations, packs, inode-value prefetch mode).
#[derive(Clone, Default)]
pub(crate) struct SharedContext {
    pub(in crate::diagnostic) locations: SharedLocator<super::reader::LocatorMatch>,
    pub(in crate::diagnostic) packs: SharedPacks,
    pub(in crate::diagnostic) values: SharedValues,
    pub(in crate::diagnostic) bulk_values: bool,
}

impl SharedContext {
    pub fn store() -> Self {
        Self {
            bulk_values: true,
            ..Self::default()
        }
    }

    pub fn project() -> Self {
        Self {
            bulk_values: false,
            ..Self::default()
        }
    }
}

/// Byte-and-window credit tracker for the remote pipeline.
pub(in crate::diagnostic) struct Budget {
    state: Mutex<(usize, usize, bool)>,
    cv: Condvar,
}

impl Budget {
    pub fn new() -> Self {
        Self {
            state: Mutex::new((0, 0, false)),
            cv: Condvar::new(),
        }
    }

    pub fn can_fit(&self, bytes: usize) -> bool {
        let Ok(guard) = self.state.lock() else {
            return false;
        };
        if guard.2 {
            return false;
        }
        let fits_bytes = guard.0 == 0 || guard.0.saturating_add(bytes) <= IN_FLIGHT_BYTES;
        let fits_windows = guard.1 < MAX_IN_FLIGHT_WINDOWS;
        fits_bytes && fits_windows
    }

    pub fn acquire(
        &self,
        bytes: usize,
        check: impl Fn() -> Result<(), crate::backend::error::BackendError>,
    ) -> Result<(), crate::backend::error::BackendError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| crate::backend::error::BackendError::Unknown)?;
        loop {
            check()?;
            if guard.2 {
                return Err(crate::backend::error::BackendError::Closed);
            }
            let fits_bytes = guard.0 == 0 || guard.0.saturating_add(bytes) <= IN_FLIGHT_BYTES;
            let fits_windows = guard.1 < MAX_IN_FLIGHT_WINDOWS;
            if fits_bytes && fits_windows {
                guard.0 = guard.0.saturating_add(bytes);
                guard.1 += 1;
                return Ok(());
            }
            let (next, _) = self
                .cv
                .wait_timeout(guard, std::time::Duration::from_millis(10))
                .map_err(|_| crate::backend::error::BackendError::Unknown)?;
            guard = next;
        }
    }

    pub fn release(&self, bytes: usize) {
        if let Ok(mut guard) = self.state.lock() {
            guard.0 = guard.0.saturating_sub(bytes);
            guard.1 = guard.1.saturating_sub(1);
            self.cv.notify_all();
        }
    }

    pub fn close(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.2 = true;
            self.cv.notify_all();
        }
    }
}
