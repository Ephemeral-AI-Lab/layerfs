//! Bounded snapshot-scoped caches shared across verification peers (one audit lifetime).
use layerfs_content::{inode_leaf::INODE_VALUE_BYTES, ObjectId};
use layerfs_storage::location::{PackDomain, PackInfo};
use layerfs_storage::port::PersistedPack;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

pub(in crate::diagnostic) const SHARED_META_LOCATORS: usize = 8 * 1024;
pub(in crate::diagnostic) const SHARED_DATA_LOCATORS: usize = 8 * 1024;
pub(in crate::diagnostic) const SHARED_META_PACK_BYTES: usize = 12 * 1024 * 1024;
pub(in crate::diagnostic) const SHARED_DATA_PACK_BYTES: usize = 28 * 1024 * 1024;
pub(in crate::diagnostic) const SHARED_CANONICAL_META_BYTES: usize = 4 * 1024 * 1024;
pub(in crate::diagnostic) const MAX_SHARED_CANONICAL_OBJECT: usize = 64 * 1024;
pub(in crate::diagnostic) const SHARED_INODE_VALUES: usize = 32 * 1024;
pub(in crate::diagnostic) const SHARED_CHUNK_FACTS: usize = 64 * 1024;

/// Immutable authenticated pack body shared via `Arc<Vec<u8>>` without body copies.
#[derive(Clone)]
pub(in crate::diagnostic) struct CachedPack {
    info: PackInfo,
    body: Arc<Vec<u8>>,
}

impl CachedPack {
    pub fn from_persisted(pack: PersistedPack) -> Self {
        let (info, body) = pack.into_parts();
        Self {
            info,
            body: Arc::new(body),
        }
    }
    pub fn info(&self) -> PackInfo {
        self.info
    }
    pub fn body(&self) -> &[u8] {
        &self.body
    }
    pub fn body_arc(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.body)
    }
}

pub(in crate::diagnostic) struct GenMap<K, V> {
    young: HashMap<K, V>,
    old: HashMap<K, V>,
    limit: usize,
    young_bytes: usize,
}

impl<K: Eq + Hash, V> GenMap<K, V> {
    pub fn new(limit: usize) -> Self {
        Self {
            young: HashMap::new(),
            old: HashMap::new(),
            limit,
            young_bytes: 0,
        }
    }
    pub fn contains_key(&self, key: &K) -> bool {
        self.young.contains_key(key) || self.old.contains_key(key)
    }
    pub fn get(&self, key: &K) -> Option<&V> {
        self.young.get(key).or_else(|| self.old.get(key))
    }
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        if self.young.contains_key(key) {
            self.young.get_mut(key)
        } else {
            self.old.get_mut(key)
        }
    }
    pub fn insert(&mut self, key: K, value: V) {
        if let Some(slot) = self.old.get_mut(&key) {
            *slot = value;
            return;
        }
        if !self.young.contains_key(&key) && self.young.len() >= self.limit {
            self.old = std::mem::take(&mut self.young);
        }
        self.young.insert(key, value);
    }
    // Byte-limited entries are immutable within one snapshot. A new
    // generation discards every charge and entry from the old one.
    fn cache_bytes(&mut self, key: K, value: V, bytes: usize) {
        if bytes > self.limit || self.contains_key(&key) {
            return;
        }
        if self.young_bytes.saturating_add(bytes) > self.limit {
            self.old = std::mem::take(&mut self.young);
            self.young_bytes = 0;
        }
        self.young_bytes += bytes;
        self.young.insert(key, value);
    }
    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.young.remove(key).or_else(|| self.old.remove(key))
    }
    pub fn clear(&mut self) {
        self.young_bytes = 0;
        self.young.clear();
        self.old.clear();
    }
}

#[derive(Clone)]
pub(in crate::diagnostic) struct SharedMap<K, V>(Arc<Mutex<GenMap<K, V>>>);

impl<K: Eq + Hash, V: Clone> SharedMap<K, V> {
    pub fn new(total_limit: usize) -> Self {
        Self(Arc::new(Mutex::new(GenMap::new(total_limit / 2))))
    }
    pub fn get(&self, key: &K) -> Option<V> {
        self.0.lock().ok()?.get(key).cloned()
    }
    pub fn cache_bytes(&self, key: K, value: V, bytes: usize) {
        if let Ok(mut map) = self.0.lock() {
            map.cache_bytes(key, value, bytes);
        }
    }
    pub fn insert(&self, key: K, value: V) {
        if let Ok(mut map) = self.0.lock() {
            map.insert(key, value);
        }
    }
    pub fn insert_all(&self, items: impl IntoIterator<Item = (K, V)>) {
        if let Ok(mut map) = self.0.lock() {
            for (k, v) in items {
                map.insert(k, v);
            }
        }
    }
    pub fn clear(&self) {
        if let Ok(mut map) = self.0.lock() {
            map.clear();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::diagnostic) struct ChunkFact {
    pub canonical_len: usize,
    pub payload_len: u32,
}

#[derive(Clone)]
pub(in crate::diagnostic) struct SharedLocator<T: Clone> {
    meta: SharedMap<ObjectId, T>,
    data: SharedMap<ObjectId, T>,
}

impl<T: Clone> Default for SharedLocator<T> {
    fn default() -> Self {
        Self {
            meta: SharedMap::new(SHARED_META_LOCATORS),
            data: SharedMap::new(SHARED_DATA_LOCATORS),
        }
    }
}

impl<T: Clone> SharedLocator<T> {
    pub fn get(&self, id: &ObjectId) -> Option<T> {
        self.meta.get(id).or_else(|| self.data.get(id))
    }
    pub fn insert_batch(
        &self,
        entries: impl IntoIterator<Item = (ObjectId, T)>,
        is_meta: impl Fn(&T) -> bool,
    ) {
        let (mut meta, mut data) = (Vec::new(), Vec::new());
        for (id, value) in entries {
            if is_meta(&value) {
                meta.push((id, value));
            } else {
                data.push((id, value));
            }
        }
        if !meta.is_empty() {
            self.meta.insert_all(meta);
        }
        if !data.is_empty() {
            self.data.insert_all(data);
        }
    }
}

#[derive(Clone)]
pub(in crate::diagnostic) struct SharedPacks {
    meta: SharedMap<i64, CachedPack>,
    data: SharedMap<i64, CachedPack>,
}

impl Default for SharedPacks {
    fn default() -> Self {
        Self {
            meta: SharedMap::new(SHARED_META_PACK_BYTES),
            data: SharedMap::new(SHARED_DATA_PACK_BYTES),
        }
    }
}

impl SharedPacks {
    pub fn get(&self, pack_id: i64) -> Option<CachedPack> {
        self.meta.get(&pack_id).or_else(|| self.data.get(&pack_id))
    }
    pub fn insert(&self, pack: CachedPack) {
        let info = pack.info();
        let lane = match info.domain {
            PackDomain::Metadata => &self.meta,
            PackDomain::Payload => &self.data,
        };
        lane.cache_bytes(info.pack_id, pack, info.length);
    }
}

#[derive(Clone)]
pub(crate) struct SharedContext {
    pub(in crate::diagnostic) locations: SharedLocator<super::reader::LocatorMatch>,
    pub(in crate::diagnostic) packs: SharedPacks,
    pub(in crate::diagnostic) canonical: SharedMap<ObjectId, Arc<[u8]>>,
    pub(in crate::diagnostic) values: SharedMap<u32, [u8; INODE_VALUE_BYTES]>,
    pub(in crate::diagnostic) chunks: SharedMap<ObjectId, ChunkFact>,
}

impl Default for SharedContext {
    fn default() -> Self {
        Self {
            locations: SharedLocator::default(),
            packs: SharedPacks::default(),
            canonical: SharedMap::new(SHARED_CANONICAL_META_BYTES),
            values: SharedMap::new(SHARED_INODE_VALUES),
            chunks: SharedMap::new(SHARED_CHUNK_FACTS),
        }
    }
}
