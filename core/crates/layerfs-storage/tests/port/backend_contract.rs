//! Contract tests for `PackCatalog`, `ExternalPackStore`, `ConfirmedExternalPack`
//! and `CatalogBackend` covering inline, hybrid and all-external layouts plus
//! every write/read failure mode required by layerfs-project#525.

use layerfs_content::{construct_bytes, read_range, ObjectId, ObjectRole};
use layerfs_storage::{
    error::StorageError,
    location::{InodeValueRow, LocatedObject, ObjectLocation, PackDomain, PackInfo, SignatureRow},
    pack::{assemble, build_group, layout::PackLane},
    policy::{
        StoragePolicy, DEPENDENCY_PACK_CACHE_BYTES, GROUP_READ_BYTES, READ_OBJECT_LIMIT,
        SINGLETON_PACK_LIMIT,
    },
    port::*,
    Storage,
};
use layerfs_telemetry::timer::Timing;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{mpsc, Arc, Mutex},
};

#[derive(Clone)]
struct StoredExternal {
    store_id: ExternalStoreId,
    prefix: String,
    instance_hex: String,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    create_calls: Arc<Mutex<Vec<String>>>,
    read_calls: Arc<Mutex<Vec<(String, usize)>>>,
    range_calls: Arc<Mutex<Vec<(String, PackRange)>>>,
    /// When set, the next `create_if_absent` writes the bytes and returns this error.
    lost_ack_after_write: Arc<Mutex<Option<PersistenceError>>>,
    /// When set, the next `create_if_absent` returns this error without writing.
    fail_before_write: Arc<Mutex<Option<PersistenceError>>>,
    /// When set, the next `read_range` returns a truncated slice.
    truncate_next_range: Arc<Mutex<bool>>,
    /// When set, the next `read_pack` appends one extra byte to simulate an oversized reply.
    oversize_next_read: Arc<Mutex<bool>>,
    /// When set, `pack_key` fails for packs whose `pack_id` equals this value.
    fail_key_for_pack_id: Arc<Mutex<Option<i64>>>,
    /// When set, `pack_key` always returns this fixed key (to test duplicate key rejection).
    force_key: Arc<Mutex<Option<ExternalPackKey>>>,
    /// Optional hook signaled right after `create_if_absent` completes.
    on_create_done: Arc<Mutex<Option<mpsc::Sender<bool>>>>,
    /// When set, the next `read_pack` or `read_range` returns this error.
    fail_next_read: Arc<Mutex<Option<PersistenceError>>>,
}

impl StoredExternal {
    fn new(prefix: &str) -> Self {
        let ns = format!("test-store:{prefix}");
        Self {
            store_id: ExternalStoreId::for_namespace(&ns).unwrap(),
            prefix: prefix.to_owned(),
            instance_hex: "0123456789abcdef0123456789abcdef".to_owned(),
            objects: Arc::new(Mutex::new(BTreeMap::new())),
            create_calls: Arc::new(Mutex::new(Vec::new())),
            read_calls: Arc::new(Mutex::new(Vec::new())),
            range_calls: Arc::new(Mutex::new(Vec::new())),
            lost_ack_after_write: Arc::new(Mutex::new(None)),
            fail_before_write: Arc::new(Mutex::new(None)),
            truncate_next_range: Arc::new(Mutex::new(false)),
            oversize_next_read: Arc::new(Mutex::new(false)),
            fail_key_for_pack_id: Arc::new(Mutex::new(None)),
            force_key: Arc::new(Mutex::new(None)),
            on_create_done: Arc::new(Mutex::new(None)),
            fail_next_read: Arc::new(Mutex::new(None)),
        }
    }

    fn key_for(&self, info: PackInfo) -> ExternalPackKey {
        ExternalPackKey::for_pack(&self.prefix, &self.instance_hex, info).unwrap()
    }

    fn total_ops(&self) -> usize {
        self.create_calls.lock().unwrap().len()
            + self.read_calls.lock().unwrap().len()
            + self.range_calls.lock().unwrap().len()
    }

    fn object_count(&self) -> usize {
        self.objects.lock().unwrap().len()
    }
}

impl ExternalPackStore for StoredExternal {
    fn store_id(&self) -> ExternalStoreId {
        self.store_id
    }

    fn pack_key(&self, info: PackInfo) -> Result<ExternalPackKey, PersistenceError> {
        if let Some(forced) = self.force_key.lock().unwrap().clone() {
            return Ok(forced);
        }
        if *self.fail_key_for_pack_id.lock().unwrap() == Some(info.pack_id) {
            return Err(PersistenceError::Malformed);
        }
        ExternalPackKey::for_pack(&self.prefix, &self.instance_hex, info)
    }

    fn create_if_absent(
        &self,
        key: &ExternalPackKey,
        body: &[u8],
        _deadline: Option<std::time::Instant>,
    ) -> Result<ExternalPackWrite, PersistenceError> {
        self.create_calls
            .lock()
            .unwrap()
            .push(key.as_str().to_owned());
        if let Some(err) = self.fail_before_write.lock().unwrap().take() {
            return Err(err);
        }
        let mut objects = self.objects.lock().unwrap();
        let outcome = if objects.contains_key(key.as_str()) {
            ExternalPackWrite::AlreadyExists
        } else {
            objects.insert(key.as_str().to_owned(), body.to_vec());
            ExternalPackWrite::Created
        };
        drop(objects);
        if let Some(tx) = self.on_create_done.lock().unwrap().take() {
            let _ = tx.send(true);
        }
        if let Some(err) = self.lost_ack_after_write.lock().unwrap().take() {
            return Err(err);
        }
        Ok(outcome)
    }

    fn read_pack(
        &self,
        key: &ExternalPackKey,
        expected_len: usize,
        _deadline: Option<std::time::Instant>,
    ) -> Result<Vec<u8>, PersistenceError> {
        self.read_calls
            .lock()
            .unwrap()
            .push((key.as_str().to_owned(), expected_len));
        if let Some(err) = self.fail_next_read.lock().unwrap().take() {
            return Err(err);
        }
        let mut bytes = self
            .objects
            .lock()
            .unwrap()
            .get(key.as_str())
            .cloned()
            .ok_or(PersistenceError::Missing)?;
        let mut oversize = self.oversize_next_read.lock().unwrap();
        if *oversize {
            *oversize = false;
            bytes.push(0xaa);
        }
        if bytes.len() != expected_len {
            return Err(PersistenceError::Malformed);
        }
        Ok(bytes)
    }

    fn read_range(
        &self,
        key: &ExternalPackKey,
        range: PackRange,
        expected_total_len: usize,
        _deadline: Option<std::time::Instant>,
    ) -> Result<Vec<u8>, PersistenceError> {
        self.range_calls
            .lock()
            .unwrap()
            .push((key.as_str().to_owned(), range));
        if let Some(err) = self.fail_next_read.lock().unwrap().take() {
            return Err(err);
        }
        let bytes = self
            .objects
            .lock()
            .unwrap()
            .get(key.as_str())
            .cloned()
            .ok_or(PersistenceError::Missing)?;
        if bytes.len() != expected_total_len {
            return Err(PersistenceError::Malformed);
        }
        let end = range
            .offset
            .checked_add(range.length)
            .ok_or(PersistenceError::Malformed)?;
        let mut slice = bytes
            .get(range.offset..end)
            .ok_or(PersistenceError::Malformed)?
            .to_vec();
        let mut trunc = self.truncate_next_range.lock().unwrap();
        if *trunc {
            *trunc = false;
            slice.pop();
        }
        Ok(slice)
    }
}

#[derive(Clone)]
enum RecordedPack {
    Inline {
        info: PackInfo,
        body: Arc<Vec<u8>>,
    },
    External {
        info: PackInfo,
        key: ExternalPackKey,
        directory: Vec<u8>,
    },
}

impl RecordedPack {
    fn info(&self) -> PackInfo {
        match self {
            Self::Inline { info, .. } | Self::External { info, .. } => *info,
        }
    }
}

#[derive(Clone)]
struct CatalogState {
    policy: StoragePolicy,
    packs: BTreeMap<i64, RecordedPack>,
    objects: BTreeMap<ObjectId, ObjectLocation>,
    values: BTreeMap<u32, [u8; 73]>,
    signatures: BTreeMap<usize, SignatureRow>,
    next_pack: i64,
    next_ordinal: u64,
    register_calls: usize,
    inline_read_calls: usize,
    inline_group_calls: usize,
    fail_register: VecDeque<PersistenceError>,
    lost_ack_after_register: bool,
    /// When true, `register` checks that every non-`None` delta base exists
    /// in the catalog or in this same batch (atomic dependency check).
    enforce_bases: bool,
    /// When true, `read_inline_packs` flips the reported pack length to test auth.
    corrupt_next_inline_info: bool,
    /// When true, `locate_packs` reports `info.length = SINGLETON_PACK_LIMIT` for all rows.
    spoof_large_lengths: Option<usize>,
    /// When true, `publication_peer` returns a cloned handle sharing `state`.
    support_peer: bool,
    /// Optional peer store override for testing peer mismatch detection.
    peer_store_id: Option<Option<ExternalStoreId>>,
}

impl Default for CatalogState {
    fn default() -> Self {
        Self {
            policy: StoragePolicy::frozen_default(),
            packs: BTreeMap::new(),
            objects: BTreeMap::new(),
            values: BTreeMap::new(),
            signatures: BTreeMap::new(),
            next_pack: 1,
            next_ordinal: 1,
            register_calls: 0,
            inline_read_calls: 0,
            inline_group_calls: 0,
            fail_register: VecDeque::new(),
            lost_ack_after_register: false,
            enforce_bases: true,
            corrupt_next_inline_info: false,
            spoof_large_lengths: None,
            support_peer: false,
            peer_store_id: None,
        }
    }
}

#[derive(Clone)]
struct TestCatalog {
    mode: LayoutMode,
    store_id: Option<ExternalStoreId>,
    state: Arc<Mutex<CatalogState>>,
}

#[derive(Clone, Copy)]
enum LayoutMode {
    Inline,
    Hybrid,
    AllExternal,
}

impl TestCatalog {
    fn new(mode: LayoutMode, store_id: Option<ExternalStoreId>) -> Self {
        Self {
            mode,
            store_id,
            state: Arc::new(Mutex::new(CatalogState::default())),
        }
    }

    fn snapshot_state(&self) -> CatalogState {
        self.state.lock().unwrap().clone()
    }
}

impl PackCatalog for TestCatalog {
    fn external_store_id(&self) -> Option<ExternalStoreId> {
        self.store_id
    }

    fn placement(&self, info: PackInfo) -> PackPlacement {
        match (self.mode, info.domain) {
            (LayoutMode::Inline, _) => PackPlacement::Inline,
            (LayoutMode::Hybrid, PackDomain::Metadata) => PackPlacement::Inline,
            (LayoutMode::Hybrid, PackDomain::Payload) => PackPlacement::External,
            (LayoutMode::AllExternal, _) => PackPlacement::External,
        }
    }

    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        Ok(self.state.lock().unwrap().policy)
    }

    fn locate(
        &self,
        ids: &[ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        assert!(ids.len() <= READ_OBJECT_LIMIT);
        let state = self.state.lock().unwrap();
        out.clear();
        for id in ids.iter().copied().collect::<BTreeSet<_>>() {
            if let Some(location) = state.objects.get(&id) {
                let pack = state
                    .packs
                    .get(&location.pack_id)
                    .ok_or(PersistenceError::Missing)?;
                out.push(LocatedObject {
                    location: *location,
                    pack: pack.info(),
                });
            }
        }
        Ok(())
    }

    fn locate_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<(i64, CatalogPackLocation)>,
    ) -> Result<(), PersistenceError> {
        let state = self.state.lock().unwrap();
        out.clear();
        for id in ids {
            // Contract: omit absent pack ids so callers report Missing per entry/call.
            let Some(entry) = state.packs.get(id) else {
                continue;
            };
            let spoof = state.spoof_large_lengths;
            let loc = match entry {
                RecordedPack::Inline { info, .. } => {
                    let mut info = *info;
                    if let Some(len) = spoof {
                        info.length = len;
                    }
                    CatalogPackLocation::Inline { info }
                }
                RecordedPack::External { info, key, .. } => {
                    let mut info = *info;
                    if let Some(len) = spoof {
                        info.length = len;
                    }
                    CatalogPackLocation::External {
                        info,
                        key: key.clone(),
                        directory: None,
                        record_index: None,
                    }
                }
            };
            out.push((*id, loc));
        }
        Ok(())
    }

    fn read_inline_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        let mut state = self.state.lock().unwrap();
        state.inline_read_calls += 1;
        out.clear();
        for id in ids {
            match state.packs.get(id) {
                Some(RecordedPack::Inline { info, body }) => {
                    let pack = PersistedPack::authenticate(*info, body.as_ref().clone())?;
                    out.push(pack);
                }
                _ => return Err(PersistenceError::Missing),
            }
        }
        if state.corrupt_next_inline_info {
            state.corrupt_next_inline_info = false;
            // Replace with a different valid inline pack so `pack.info() != expected_info`.
            if let Some(other) = state.packs.values().find_map(|p| match p {
                RecordedPack::Inline { info, body } if info.pack_id != ids[0] => {
                    Some(PersistedPack::authenticate(*info, body.as_ref().clone()).unwrap())
                }
                _ => None,
            }) {
                out[0] = other;
            }
        }
        assert!(out.iter().map(|p| p.body().len()).sum::<usize>() <= DEPENDENCY_PACK_CACHE_BYTES);
        Ok(())
    }

    fn read_inline_groups(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<GroupReadAnswer>,
    ) -> Result<(), PersistenceError> {
        {
            let mut state = self.state.lock().unwrap();
            state.inline_group_calls += 1;
        }
        out.clear();
        let state = self.state.lock().unwrap();
        for read in reads {
            match state.packs.get(&read.pack.pack_id) {
                Some(RecordedPack::Inline { info, body }) => {
                    if *info != read.pack {
                        out.clear();
                        return Err(PersistenceError::Malformed);
                    }
                    if read.ranges.is_empty() {
                        out.push(GroupReadAnswer::Whole(PersistedPack::authenticate(
                            *info,
                            body.as_ref().clone(),
                        )?));
                    } else {
                        let mut slices = Vec::with_capacity(read.ranges.len());
                        for range in &read.ranges {
                            let end = range
                                .offset
                                .checked_add(range.length)
                                .ok_or(PersistenceError::Malformed)?;
                            let slice = if read.short {
                                let start = range.offset.min(body.len());
                                body[start..end.min(body.len())].to_vec()
                            } else {
                                body.get(range.offset..end)
                                    .ok_or(PersistenceError::Malformed)?
                                    .to_vec()
                            };
                            slices.push(slice);
                        }
                        out.push(GroupReadAnswer::Ranges(slices));
                    }
                }
                _ => {
                    out.clear();
                    return Err(PersistenceError::Missing);
                }
            }
        }
        Ok(())
    }

    fn read_inline_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<PersistedPackRead, PersistenceError> {
        let state = self.state.lock().unwrap();
        match state.packs.get(&id) {
            Some(RecordedPack::Inline { info, body }) => {
                PersistedPackRead::acquire(*info, plan, |offset, buf| {
                    let bytes = body
                        .get(offset..offset + buf.len())
                        .ok_or(PersistenceError::Malformed)?;
                    buf.copy_from_slice(bytes);
                    Ok(())
                })
            }
            _ => Err(PersistenceError::Missing),
        }
    }

    fn read_inline_scoped(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Result<AcquiredPackRead, PersistenceError> {
        let state = self.state.lock().unwrap();
        match state.packs.get(&id) {
            Some(RecordedPack::Inline { info, body }) => {
                AcquiredPackRead::acquire(*info, plan, |offset, buf| {
                    let bytes = body
                        .get(offset..offset + buf.len())
                        .ok_or(PersistenceError::Malformed)?;
                    buf.copy_from_slice(bytes);
                    Ok(())
                })
            }
            _ => Err(PersistenceError::Missing),
        }
    }

    fn inode_values(
        &self,
        ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        let state = self.state.lock().unwrap();
        out.clear();
        for ordinal in ordinals {
            if let Some(value) = state.values.get(ordinal) {
                out.push(InodeValueRow {
                    ordinal: *ordinal,
                    value: *value,
                });
            }
        }
        Ok(())
    }

    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        *out = self
            .state
            .lock()
            .unwrap()
            .signatures
            .values()
            .copied()
            .collect();
        out.sort_by_key(|r| r.stamp);
        Ok(())
    }

    fn reserve(&self, request: Reserve) -> Result<Reserved, PersistenceError> {
        let mut state = self.state.lock().unwrap();
        let first_pack_id = state.next_pack;
        let first_ordinal =
            u32::try_from(state.next_ordinal).map_err(|_| PersistenceError::Malformed)?;
        state.next_pack += request.packs as i64;
        state.next_ordinal += request.ordinals as u64;
        Ok(Reserved {
            first_pack_id,
            first_ordinal,
        })
    }

    fn register(&self, batch: &CatalogPublication) -> Result<Published, PersistenceError> {
        batch.validate(self.publication_bytes(), self.external_store_id())?;
        let mut state = self.state.lock().unwrap();
        state.register_calls += 1;
        if let Some(err) = state.fail_register.pop_front() {
            return Err(err);
        }
        let mut next = state.clone();
        for pack in batch.inline_packs() {
            let info = pack.info();
            if next.packs.contains_key(&info.pack_id) {
                return Err(PersistenceError::Malformed);
            }
            next.next_pack = next.next_pack.max(info.pack_id + 1);
            next.packs.insert(
                info.pack_id,
                RecordedPack::Inline {
                    info,
                    body: pack.body().clone(),
                },
            );
        }
        for pack in batch.external_packs() {
            let info = pack.info();
            if next.packs.contains_key(&info.pack_id) {
                return Err(PersistenceError::Malformed);
            }
            next.next_pack = next.next_pack.max(info.pack_id + 1);
            next.packs.insert(
                info.pack_id,
                RecordedPack::External {
                    info,
                    key: pack.key().clone(),
                    directory: pack.directory().to_vec(),
                },
            );
        }
        let mut lost = Vec::new();
        let batch_ids: BTreeSet<ObjectId> = batch.objects().iter().map(|o| o.object_id).collect();
        for row in batch.objects() {
            if !next.packs.contains_key(&row.pack_id) {
                return Err(PersistenceError::Malformed);
            }
            if next.enforce_bases {
                if let Some(base) = row.base {
                    if !batch_ids.contains(&base) && !next.objects.contains_key(&base) {
                        return Err(PersistenceError::Refused {
                            status: "lost base".to_owned(),
                        });
                    }
                }
            }
            if let std::collections::btree_map::Entry::Vacant(entry) =
                next.objects.entry(row.object_id)
            {
                entry.insert(*row);
            } else {
                lost.push(row.object_id);
            }
        }
        for row in batch.inode_values() {
            if next.values.insert(row.ordinal, row.value).is_some() {
                return Err(PersistenceError::Malformed);
            }
            next.next_ordinal = next.next_ordinal.max(u64::from(row.ordinal) + 1);
        }
        for row in batch.signatures() {
            if !next.objects.contains_key(&row.object_id) {
                return Err(PersistenceError::Malformed);
            }
            next.signatures.insert(row.slot, *row);
        }
        if let Some((first, count)) = batch.release_ordinals() {
            if u64::from(first) + count as u64 == next.next_ordinal {
                next.next_ordinal = u64::from(first);
            }
        }
        let lost_ack = next.lost_ack_after_register;
        next.lost_ack_after_register = false;
        *state = next;
        if lost_ack {
            return Err(PersistenceError::Uncertain);
        }
        Ok(Published { lost })
    }

    fn publication_peer(&self) -> Result<Option<Arc<dyn PackCatalog>>, PersistenceError> {
        let state = self.state.lock().unwrap();
        if !state.support_peer {
            return Ok(None);
        }
        let store_id = state.peer_store_id.unwrap_or(self.store_id);
        Ok(Some(Arc::new(TestCatalog {
            mode: self.mode,
            store_id,
            state: Arc::clone(&self.state),
        })))
    }
}

fn make_chunk_publication(pack_id: i64, tag: u8) -> (Publication, ObjectId) {
    let payload = vec![tag; 64];
    let mut record = vec![0u8];
    record.extend_from_slice(&payload);
    let body = Arc::new(
        assemble(
            PackLane::Chunk,
            &[build_group(PackLane::Chunk, &[record], None).unwrap()],
        )
        .unwrap(),
    );
    let pack = PublishedPack::seal(pack_id, PackDomain::Payload, body);
    let id = ObjectId::from_bytes(&[tag; 32]).unwrap();
    let loc = ObjectLocation {
        object_id: id,
        role: ObjectRole::Chunk,
        canonical_length: payload.len(),
        pack_id,
        group_number: 0,
        record_number: 0,
        base: None,
    };
    let pub_batch = Publication {
        packs: vec![pack],
        objects: vec![loc],
        ..Publication::default()
    };
    (pub_batch, id)
}

fn make_metadata_publication(pack_id: i64, tag: u8) -> (Publication, ObjectId) {
    let payload = vec![tag; 64];
    let mut record = vec![0u8];
    record.extend_from_slice(&payload);
    let body = Arc::new(
        assemble(
            PackLane::Ordinary,
            &[build_group(PackLane::Ordinary, &[record], None).unwrap()],
        )
        .unwrap(),
    );
    let pack = PublishedPack::seal(pack_id, PackDomain::Metadata, body);
    let mut id_bytes = [tag; 32];
    id_bytes[0] ^= 0xa5;
    let id = ObjectId::from_bytes(&id_bytes).unwrap();
    let loc = ObjectLocation {
        object_id: id,
        role: ObjectRole::DirectoryLeaf,
        canonical_length: payload.len(),
        pack_id,
        group_number: 0,
        record_number: 0,
        base: None,
    };
    let pub_batch = Publication {
        packs: vec![pack],
        objects: vec![loc],
        ..Publication::default()
    };
    (pub_batch, id)
}

fn save_payload(storage: &Storage, bytes: &[u8]) -> ObjectId {
    let save = storage.begin_save().unwrap();
    let out = Timing::disabled("construct", |scope| {
        construct_bytes(
            storage.policy().construction(),
            &storage.policy().construction().capacities(),
            bytes,
            &mut save.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap();
    save.finish().unwrap();
    out.root
}

fn read_payload(storage: &Storage, root: ObjectId, len: u64) -> Vec<u8> {
    let mut out = Vec::new();
    Timing::disabled("read", |scope| {
        read_range(
            &storage.reader().unwrap(),
            root,
            0..len,
            &mut out,
            scope.child("read"),
        )
    })
    .0
    .unwrap();
    out
}

struct WholePlan;
impl PackReadPlan for WholePlan {
    fn select(&mut self, _: PackInfo, _: &[u8]) -> Result<PackReadChoice, PersistenceError> {
        Ok(PackReadChoice::Whole)
    }
}

fn sample_data(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i.wrapping_mul(37) ^ (i >> 5)) as u8))
        .collect()
}

/// Deterministic SplitMix64 PRNG for seeded randomized contract testing.
struct SplitMix64(u64);
impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn key_oracle_accepts(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_EXTERNAL_PACK_KEY_BYTES {
        return false;
    }
    if raw.starts_with('/') || raw.ends_with('/') {
        return false;
    }
    for seg in raw.split('/') {
        if seg.is_empty()
            || seg == "."
            || seg == ".."
            || seg.starts_with('.')
            || seg.ends_with('.')
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
        {
            return false;
        }
    }
    true
}

#[test]
fn external_pack_key_validation_and_canonical_layout() {
    let body = vec![7u8; 64];
    let info = PackInfo {
        pack_id: 0x2a,
        domain: PackDomain::Payload,
        key: ObjectKey::for_bytes(&body),
        length: body.len(),
    };
    let with_prefix = ExternalPackKey::for_pack("team/packs", "00ff", info).unwrap();
    assert!(with_prefix
        .as_str()
        .starts_with("team/packs/00ff/000000000000002a-"));
    assert!(with_prefix.as_str().ends_with(".lfpack"));

    let no_prefix = ExternalPackKey::for_pack("", "abcd", info).unwrap();
    assert!(no_prefix.as_str().starts_with("abcd/000000000000002a-"));

    for bad in [
        "",
        "/leading",
        "trailing/",
        "double//slash",
        "dot/./seg",
        "parent/../seg",
        "back\\slash",
        "has space",
        "ctrl\nchar",
        "%2e%2e/escape",
        "query?x=1",
        "frag#1",
        ".hidden",
        "dir/.hidden",
        "trailing.",
        "dir/trailing.",
        "café",
    ] {
        assert_eq!(
            ExternalPackKey::new(bad.to_owned()),
            Err(PersistenceError::Malformed),
            "expected rejection for {bad:?}"
        );
    }
    let too_long = "a".repeat(MAX_EXTERNAL_PACK_KEY_BYTES + 1);
    assert_eq!(
        ExternalPackKey::new(too_long),
        Err(PersistenceError::Malformed)
    );

    let bad_id = PackInfo { pack_id: 0, ..info };
    assert_eq!(
        ExternalPackKey::for_pack("p", "abcd", bad_id),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(
        ExternalPackKey::for_pack("p", "ABCD", info),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(
        ExternalPackKey::for_pack("p", "", info),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(
        ExternalStoreId::for_namespace(""),
        Err(PersistenceError::Malformed)
    );
}

#[test]
fn inline_hybrid_and_all_external_share_tree_ids_and_reads() {
    let data = sample_data(600_000, 11);

    let inline_ext = StoredExternal::new("unused");
    let inline_cat = TestCatalog::new(LayoutMode::Inline, None);
    let inline_backend = Arc::new(CatalogBackend::new(inline_cat, inline_ext.clone()).unwrap());
    let inline_storage = Storage::new(inline_backend.clone()).unwrap();
    let inline_root = save_payload(&inline_storage, &data);
    assert_eq!(
        inline_ext.total_ops(),
        0,
        "inline path must not call external store"
    );
    assert_eq!(
        read_payload(&inline_storage, inline_root, data.len() as u64),
        data
    );

    for (mode, label) in [
        (LayoutMode::Hybrid, "hybrid"),
        (LayoutMode::AllExternal, "all-external"),
    ] {
        let ext = StoredExternal::new(label);
        let cat = TestCatalog::new(mode, Some(ext.store_id));
        let backend = Arc::new(CatalogBackend::new(cat.clone(), ext.clone()).unwrap());
        let storage = Storage::new(backend.clone()).unwrap();
        let root = save_payload(&storage, &data);
        assert_eq!(root, inline_root, "{label} tree ID must match inline");
        assert!(ext.object_count() > 0, "{label} must write external packs");

        // Fresh Storage reader resolves locations strictly through the catalog.
        let fresh_storage = Storage::new(backend.clone()).unwrap();
        assert_eq!(read_payload(&fresh_storage, root, data.len() as u64), data);

        // Exercise read_packs, read_pack_selection and read_scoped_pack on every pack.
        let pack_ids: Vec<i64> = cat.snapshot_state().packs.keys().copied().collect();
        let mut packs = Vec::new();
        backend.read_packs(&pack_ids, &mut packs).unwrap();
        assert_eq!(packs.len(), pack_ids.len());
        for (id, pack) in pack_ids.iter().zip(&packs) {
            assert_eq!(pack.info().pack_id, *id);
            let sel = backend.read_pack_selection(*id, &mut WholePlan).unwrap();
            assert!(matches!(sel, PersistedPackRead::Whole(ref p) if p.body() == pack.body()));
            let scoped = backend.read_scoped_pack(*id, &mut WholePlan).unwrap();
            assert!(matches!(scoped, AcquiredPackRead::Whole(ref p) if p.body() == pack.body()));
        }

        // Hybrid keeps metadata packs inline while placing payload packs externally.
        if matches!(mode, LayoutMode::Hybrid) {
            let state = cat.snapshot_state();
            assert!(state.packs.values().any(|p| matches!(p, RecordedPack::Inline { info, .. } if info.domain == PackDomain::Metadata)));
            assert!(state.packs.values().any(|p| matches!(p, RecordedPack::External { info, .. } if info.domain == PackDomain::Payload)));
            assert!(state.packs.values().all(|p| match p {
                RecordedPack::Inline { info, .. } => info.domain == PackDomain::Metadata,
                RecordedPack::External {
                    info, directory, ..
                } => info.domain == PackDomain::Payload && !directory.is_empty(),
            }));
            for (id, pack) in pack_ids.iter().zip(&packs) {
                if let Some(RecordedPack::External { directory, .. }) = state.packs.get(id) {
                    assert_eq!(directory.as_slice(), &pack.body()[..directory.len()]);
                }
            }
        }
    }
}

#[test]
fn cross_store_confirmation_and_mismatched_adapter_are_rejected() {
    let ext_a = StoredExternal::new("store-a");
    let ext_b = StoredExternal::new("store-b");
    let cat_b = TestCatalog::new(LayoutMode::AllExternal, Some(ext_b.store_id));

    // Adapter rejects mismatched catalog vs external store id up front.
    assert!(matches!(
        CatalogBackend::new(cat_b.clone(), ext_a.clone()),
        Err(PersistenceError::Malformed)
    ));

    // A pack confirmed against store A cannot be registered into catalog B.
    let (batch, _) = make_chunk_publication(1, 0x21);
    let confirmed_a = ConfirmedExternalPack::confirm(&ext_a, &batch.packs[0], None).unwrap();
    assert_eq!(confirmed_a.store_id(), ext_a.store_id);
    assert!(matches!(
        CatalogPublication::new(
            Some(ext_a.store_id),
            Vec::new(),
            vec![confirmed_a],
            batch.objects.clone(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            cat_b.publication_bytes(),
        )
        .and_then(|pub_a| cat_b.register(&pub_a)),
        Err(PersistenceError::Malformed)
    ));
    assert!(cat_b.snapshot_state().packs.is_empty());

    // Passing store_id B to CatalogPublication::new with a store-A proof fails immediately.
    let confirmed_a2 = ConfirmedExternalPack::confirm(&ext_a, &batch.packs[0], None).unwrap();
    assert_eq!(
        CatalogPublication::new(
            Some(ext_b.store_id),
            Vec::new(),
            vec![confirmed_a2],
            batch.objects.clone(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            cat_b.publication_bytes(),
        )
        .unwrap_err(),
        PersistenceError::Malformed
    );

    // External placement against a catalog with `external_store_id() == None` fails pre-upload.
    let cat_none = TestCatalog::new(LayoutMode::AllExternal, None);
    let backend_none = CatalogBackend::new(cat_none, ext_a.clone()).unwrap();
    let ops_before = ext_a.total_ops();
    assert_eq!(
        backend_none.prepare_publication(&batch).unwrap_err(),
        PersistenceError::Malformed
    );
    assert_eq!(ext_a.total_ops(), ops_before);
}

#[test]
fn same_key_race_accepts_matching_bytes_and_rejects_mismatch_or_oversize() {
    let ext = StoredExternal::new("race");
    let cat = TestCatalog::new(LayoutMode::Hybrid, Some(ext.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    let (batch, id) = make_chunk_publication(1, 0x33);
    let pack = &batch.packs[0];
    let key = ext.key_for(pack.info());

    // Pre-seed identical bytes: AlreadyExists verifies equality with expected_len and registers.
    ext.objects
        .lock()
        .unwrap()
        .insert(key.as_str().to_owned(), pack.body().as_ref().clone());
    let published = backend.publish(&batch).unwrap();
    assert!(published.lost.is_empty());
    assert_eq!(ext.create_calls.lock().unwrap().len(), 1);
    assert_eq!(
        *ext.read_calls.lock().unwrap(),
        vec![(key.as_str().to_owned(), pack.body().len())]
    );
    assert!(cat.snapshot_state().objects.contains_key(&id));

    // Pre-seed corrupted bytes at a new key: must refuse with Malformed and never register.
    let (bad_batch, bad_id) = make_chunk_publication(2, 0x44);
    let bad_pack = &bad_batch.packs[0];
    let bad_key = ext.key_for(bad_pack.info());
    let mut corrupt = bad_pack.body().as_ref().clone();
    corrupt[bad_pack.body().len() - 1] ^= 0xff;
    ext.objects
        .lock()
        .unwrap()
        .insert(bad_key.as_str().to_owned(), corrupt);
    let reg_before = cat.snapshot_state().register_calls;
    assert_eq!(
        backend.publish(&bad_batch),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(cat.snapshot_state().register_calls, reg_before);
    assert!(!cat.snapshot_state().objects.contains_key(&bad_id));
    assert!(!cat.snapshot_state().packs.contains_key(&2));

    // Pre-seed matching bytes but simulate an oversized reply on AlreadyExists read-back.
    let (over_batch, _) = make_chunk_publication(3, 0x45);
    let over_pack = &over_batch.packs[0];
    let over_key = ext.key_for(over_pack.info());
    ext.objects.lock().unwrap().insert(
        over_key.as_str().to_owned(),
        over_pack.body().as_ref().clone(),
    );
    *ext.oversize_next_read.lock().unwrap() = true;
    assert_eq!(
        backend.publish(&over_batch),
        Err(PersistenceError::Malformed)
    );
    assert!(!cat.snapshot_state().packs.contains_key(&3));

    // Oversized reply during read_packs is also refused as Malformed with expected_len passed.
    *ext.oversize_next_read.lock().unwrap() = true;
    let mut out = Vec::new();
    assert_eq!(
        backend.read_packs(&[1], &mut out),
        Err(PersistenceError::Malformed)
    );
    assert!(out.is_empty());
}

#[test]
fn read_packs_enforces_capacity_and_authenticates_inline_packs() {
    let ext = StoredExternal::new("capacity");
    let cat = TestCatalog::new(LayoutMode::Hybrid, Some(ext.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();

    let (m1, _) = make_metadata_publication(1, 0x11);
    let (m2, _) = make_metadata_publication(2, 0x12);
    let (p3, _) = make_chunk_publication(3, 0x13);
    let (p4, _) = make_chunk_publication(4, 0x14);
    backend.publish(&m1).unwrap();
    backend.publish(&m2).unwrap();
    backend.publish(&p3).unwrap();
    backend.publish(&p4).unwrap();

    // Multi-pack demand whose catalog-reported lengths exceed DEPENDENCY_PACK_CACHE_BYTES
    // must be refused with Refused("Capacity") before any inline or external body read.
    let reads_before = ext.read_calls.lock().unwrap().len();
    let inline_before = cat.snapshot_state().inline_read_calls;
    cat.state.lock().unwrap().spoof_large_lengths = Some(DEPENDENCY_PACK_CACHE_BYTES / 2 + 1024);
    let mut out = Vec::new();
    assert_eq!(
        backend.read_packs(&[3, 4], &mut out),
        Err(PersistenceError::Refused {
            status: "Capacity".to_owned()
        })
    );
    assert_eq!(ext.read_calls.lock().unwrap().len(), reads_before);
    assert_eq!(cat.snapshot_state().inline_read_calls, inline_before);

    // Metadata pack whose catalog-reported length exceeds PACK_LIMIT is Malformed before any body read.
    assert_eq!(
        backend.read_packs(&[1], &mut out),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(ext.read_calls.lock().unwrap().len(), reads_before);
    assert_eq!(cat.snapshot_state().inline_read_calls, inline_before);

    // Single pack over SINGLETON_PACK_LIMIT is Malformed before any body read.
    cat.state.lock().unwrap().spoof_large_lengths = Some(SINGLETON_PACK_LIMIT + 1);
    assert_eq!(
        backend.read_packs(&[3], &mut out),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(ext.read_calls.lock().unwrap().len(), reads_before);

    // Inline descriptor mismatch returned by catalog is rejected as Malformed.
    cat.state.lock().unwrap().spoof_large_lengths = None;
    cat.state.lock().unwrap().corrupt_next_inline_info = true;
    assert_eq!(
        backend.read_packs(&[1], &mut out),
        Err(PersistenceError::Malformed)
    );
    assert!(out.is_empty());

    // Duplicate pack IDs in read_packs are deduplicated so a repeated pack cannot
    // amplify resident memory beyond DEPENDENCY_PACK_CACHE_BYTES / SINGLETON_PACK_LIMIT.
    cat.state.lock().unwrap().corrupt_next_inline_info = false;
    let dup_ids = vec![3; READ_OBJECT_LIMIT];
    let mut dup_out = Vec::new();
    backend.read_packs(&dup_ids, &mut dup_out).unwrap();
    assert_eq!(dup_out.len(), 1);
    assert_eq!(dup_out[0].info().pack_id, 3);
}

#[test]
fn absent_pack_returns_missing_and_group_reads_use_ranges() {
    let ext = StoredExternal::new("groups");
    let cat = TestCatalog::new(LayoutMode::Hybrid, Some(ext.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();

    let (m_batch, _) = make_metadata_publication(1, 0x22);
    let (e_batch, _) = make_chunk_publication(2, 0x23);
    backend.publish(&m_batch).unwrap();
    backend.publish(&e_batch).unwrap();
    let m_info = m_batch.packs[0].info();
    let e_info = e_batch.packs[0].info();
    let missing_info = PackInfo {
        pack_id: 99,
        ..e_info
    };

    // Missing across all single/batch read paths.
    let mut packs = Vec::new();
    assert_eq!(
        backend.read_packs(&[99], &mut packs),
        Err(PersistenceError::Missing)
    );
    assert_eq!(
        backend.read_pack_selection(99, &mut WholePlan),
        Err(PersistenceError::Missing)
    );
    assert_eq!(
        backend.read_scoped_pack(99, &mut WholePlan),
        Err(PersistenceError::Missing)
    );
    let mut group_out = Vec::new();
    assert_eq!(
        backend.read_groups(
            &[GroupRead {
                pack: missing_info,
                ranges: Vec::new(),
                short: false,
            }],
            &mut group_out
        ),
        Err(PersistenceError::Missing)
    );

    // Classified group reads report Err(Missing) per absent pack while returning present rows.
    let ext_reads_before = ext.read_calls.lock().unwrap().len();
    let ext_ranges_before = ext.range_calls.lock().unwrap().len();
    let mut classified = Vec::new();
    let reqs = vec![
        GroupRead {
            pack: m_info,
            ranges: Vec::new(),
            short: false,
        },
        GroupRead {
            pack: missing_info,
            ranges: Vec::new(),
            short: false,
        },
        GroupRead {
            pack: e_info,
            ranges: vec![
                PackRange {
                    offset: 0,
                    length: 16,
                },
                PackRange {
                    offset: e_info.length - 8,
                    length: 8,
                },
            ],
            short: false,
        },
    ];
    backend
        .read_groups_classified(&reqs, &mut classified)
        .unwrap();
    assert_eq!(classified.len(), 3);
    assert!(matches!(
        &classified[0],
        Ok(GroupReadAnswer::Whole(p)) if p.body() == m_batch.packs[0].body().as_slice()
    ));
    assert_eq!(classified[1], Err(PersistenceError::Missing));
    match &classified[2] {
        Ok(GroupReadAnswer::Ranges(slices)) => {
            assert_eq!(slices[0], &e_batch.packs[0].body()[..16]);
            assert_eq!(slices[1], &e_batch.packs[0].body()[e_info.length - 8..]);
        }
        other => panic!("unexpected external ranged answer: {other:?}"),
    }
    // Classified reads enforce allow_short = false matching PostgresStorage.
    let mut over = Vec::new();
    backend
        .read_groups_classified(
            &[GroupRead {
                pack: e_info,
                ranges: vec![PackRange {
                    offset: e_info.length - 8,
                    length: 32,
                }],
                short: true,
            }],
            &mut over,
        )
        .unwrap();
    assert_eq!(over, vec![Err(PersistenceError::Malformed)]);
    assert_eq!(
        ext.read_calls.lock().unwrap().len(),
        ext_reads_before,
        "ranged read_groups must not call read_pack"
    );
    assert_eq!(ext.range_calls.lock().unwrap().len(), ext_ranges_before + 2);

    // Regular read_groups also uses read_range for external ranged demands and short=false rejects overflow.
    let ext_reads_before = ext.read_calls.lock().unwrap().len();
    backend
        .read_groups(
            &[GroupRead {
                pack: e_info,
                ranges: vec![PackRange {
                    offset: 4,
                    length: 12,
                }],
                short: false,
            }],
            &mut group_out,
        )
        .unwrap();
    assert_eq!(ext.read_calls.lock().unwrap().len(), ext_reads_before);
    assert!(matches!(
        &group_out[0],
        GroupReadAnswer::Ranges(slices) if slices[0] == e_batch.packs[0].body()[4..16]
    ));
    assert_eq!(
        backend.read_groups(
            &[GroupRead {
                pack: e_info,
                ranges: vec![PackRange {
                    offset: e_info.length - 4,
                    length: 16,
                }],
                short: false,
            }],
            &mut group_out
        ),
        Err(PersistenceError::Malformed)
    );
    assert!(group_out.is_empty());

    // Excess classified total over GROUP_READ_BYTES is refused Malformed.
    let huge = GroupRead {
        pack: PackInfo {
            length: SINGLETON_PACK_LIMIT,
            ..e_info
        },
        ranges: vec![PackRange {
            offset: 0,
            length: GROUP_READ_BYTES + 1,
        }],
        short: false,
    };
    assert_eq!(
        backend.read_groups_classified(&[huge], &mut classified),
        Err(PersistenceError::Malformed)
    );

    // Mismatched PackInfo in read_groups_classified is reported per entry rather than failing the call.
    let wrong_info = PackInfo {
        length: e_info.length + 1,
        ..e_info
    };
    let mut mixed = Vec::new();
    backend
        .read_groups_classified(
            &[
                GroupRead {
                    pack: m_info,
                    ranges: Vec::new(),
                    short: false,
                },
                GroupRead {
                    pack: wrong_info,
                    ranges: Vec::new(),
                    short: false,
                },
            ],
            &mut mixed,
        )
        .unwrap();
    assert_eq!(mixed.len(), 2);
    assert!(matches!(&mixed[0], Ok(GroupReadAnswer::Whole(_))));
    assert_eq!(mixed[1], Err(PersistenceError::Malformed));

    // Transport error during read_groups_classified fails the whole call with out cleared.
    *ext.fail_next_read.lock().unwrap() = Some(PersistenceError::BackendUnavailable);
    assert_eq!(
        backend.read_groups_classified(
            &[
                GroupRead {
                    pack: m_info,
                    ranges: Vec::new(),
                    short: false,
                },
                GroupRead {
                    pack: e_info,
                    ranges: vec![PackRange {
                        offset: 0,
                        length: 8,
                    }],
                    short: false,
                },
            ],
            &mut mixed,
        ),
        Err(PersistenceError::BackendUnavailable)
    );
    assert!(mixed.is_empty());
}

#[test]
fn publish_captured_after_overlaps_upload_and_publication_peer_shares_external() {
    let ext = StoredExternal::new("overlap");
    let cat = TestCatalog::new(LayoutMode::AllExternal, Some(ext.store_id));
    cat.state.lock().unwrap().support_peer = true;
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();

    // 1) When `after` sends true, upload completes BEFORE `after` is signaled and register commits.
    let (batch1, id1) = make_chunk_publication(1, 0x61);
    let (after_tx, after_rx) = mpsc::channel();
    let (uploaded_tx, uploaded_rx) = mpsc::channel();
    *ext.on_create_done.lock().unwrap() = Some(uploaded_tx);
    let handle = std::thread::spawn(move || {
        // Wait until upload finishes before releasing the previous wave signal.
        assert!(uploaded_rx.recv().unwrap());
        after_tx.send(true).unwrap();
    });
    let published = backend
        .publish_captured_after(&batch1, Some(after_rx))
        .unwrap();
    handle.join().unwrap();
    assert!(published.lost.is_empty());
    assert!(cat.snapshot_state().objects.contains_key(&id1));

    // 2) When `after` sends false, upload still happened before waiting, then Cancelled without register.
    let (batch2, id2) = make_chunk_publication(2, 0x62);
    let reg_before = cat.snapshot_state().register_calls;
    let (after_tx2, after_rx2) = mpsc::channel();
    after_tx2.send(false).unwrap();
    assert_eq!(
        backend.publish_captured_after(&batch2, Some(after_rx2)),
        Err(PersistenceError::Refused {
            status: "Cancelled".to_owned(),
        })
    );
    assert_eq!(ext.object_count(), 2);
    assert_eq!(cat.snapshot_state().register_calls, reg_before);
    assert!(!cat.snapshot_state().objects.contains_key(&id2));

    // 3) publication_peer shares the ExternalPackStore and can publish & read back.
    let peer = backend.publication_peer().unwrap().unwrap();
    let (batch3, id3) = make_chunk_publication(3, 0x63);
    peer.publish(&batch3).unwrap();
    assert_eq!(ext.object_count(), 3);
    let mut found = Vec::new();
    backend.locate(&[id3], &mut found).unwrap();
    assert_eq!(found.len(), 1);
    let mut packs = Vec::new();
    peer.read_packs(&[3], &mut packs).unwrap();
    assert_eq!(packs[0].body(), batch3.packs[0].body().as_slice());

    // 4) publication_peer with mismatched external_store_id is rejected.
    cat.state.lock().unwrap().peer_store_id =
        Some(Some(ExternalStoreId::for_namespace("other-store").unwrap()));
    assert!(matches!(
        backend.publication_peer(),
        Err(PersistenceError::Malformed)
    ));
}

#[test]
fn lost_upload_ack_and_crash_before_register_leave_no_dangling_reference() {
    let ext = StoredExternal::new("fault");
    let cat = TestCatalog::new(LayoutMode::Hybrid, Some(ext.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();

    let (base_batch, base_id) = make_chunk_publication(1, 0x10);
    backend.publish(&base_batch).unwrap();

    // 1) Lost upload ack after bytes hit external store.
    let (lost_batch, lost_id) = make_chunk_publication(2, 0x20);
    *ext.lost_ack_after_write.lock().unwrap() = Some(PersistenceError::Uncertain);
    let reg_before = cat.snapshot_state().register_calls;
    assert_eq!(
        backend.publish(&lost_batch),
        Err(PersistenceError::Uncertain)
    );
    assert_eq!(cat.snapshot_state().register_calls, reg_before);
    assert_eq!(
        ext.create_calls.lock().unwrap().len(),
        2,
        "no replay allowed"
    );
    let mut found = Vec::new();
    backend.locate(&[lost_id], &mut found).unwrap();
    assert!(found.is_empty());
    let mut packs = Vec::new();
    assert_eq!(
        backend.read_packs(&[2], &mut packs),
        Err(PersistenceError::Missing)
    );

    // Later independent attempt hitting the same key verifies exact bytes and succeeds.
    let published = backend.publish(&lost_batch).unwrap();
    assert!(published.lost.is_empty());
    assert!(cat.snapshot_state().objects.contains_key(&lost_id));

    // 2) Crash between upload confirmation and catalog registration.
    let (orphan_batch, orphan_id) = make_chunk_publication(3, 0x30);
    let objects_before = ext.object_count();
    let _prepared = backend.prepare_publication(&orphan_batch).unwrap();
    assert_eq!(ext.object_count(), objects_before + 1);
    assert!(!cat.snapshot_state().objects.contains_key(&orphan_id));
    assert!(!cat.snapshot_state().packs.contains_key(&3));
    assert!(cat.snapshot_state().objects.contains_key(&base_id));

    backend.read_packs(&[1], &mut packs).unwrap();
    assert_eq!(packs.len(), 1);
}

#[test]
fn lost_catalog_reply_does_not_replay_and_reopened_reader_resolves_commit() {
    let ext = StoredExternal::new("reply-loss");
    let cat = TestCatalog::new(LayoutMode::AllExternal, Some(ext.store_id));
    let backend = Arc::new(CatalogBackend::new(cat.clone(), ext.clone()).unwrap());
    let (batch, id) = make_chunk_publication(1, 0x55);

    cat.state.lock().unwrap().lost_ack_after_register = true;
    assert_eq!(backend.publish(&batch), Err(PersistenceError::Uncertain));
    assert_eq!(
        cat.snapshot_state().register_calls,
        1,
        "must not replay register"
    );
    assert_eq!(ext.object_count(), 1, "must not delete external pack");

    let reopened = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    let mut located = Vec::new();
    reopened.locate(&[id], &mut located).unwrap();
    assert_eq!(located.len(), 1);
    let mut packs = Vec::new();
    reopened.read_packs(&[1], &mut packs).unwrap();
    assert_eq!(packs[0].body(), batch.packs[0].body().as_slice());
}

#[test]
fn fused_race_reuses_confirmed_external_packs_without_reupload() {
    let ext = StoredExternal::new("fused");
    let cat = TestCatalog::new(LayoutMode::Hybrid, Some(ext.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    let (batch, id) = make_chunk_publication(1, 0x66);

    let prepared = backend.prepare_publication(&batch).unwrap();
    assert_eq!(ext.create_calls.lock().unwrap().len(), 1);

    cat.state
        .lock()
        .unwrap()
        .fail_register
        .push_back(PersistenceError::Busy);
    assert_eq!(cat.register(&prepared), Err(PersistenceError::Busy));
    assert!(!cat.snapshot_state().objects.contains_key(&id));

    cat.register(&prepared).unwrap();
    assert_eq!(
        ext.create_calls.lock().unwrap().len(),
        1,
        "fallback must reuse ConfirmedExternalPack without re-upload"
    );
    let mut packs = Vec::new();
    backend.read_packs(&[1], &mut packs).unwrap();
    assert_eq!(packs[0].body(), batch.packs[0].body().as_slice());
}

#[test]
fn invalid_batch_key_failure_and_bounds_never_upload() {
    let ext = StoredExternal::new("invalid");
    let cat = TestCatalog::new(LayoutMode::AllExternal, Some(ext.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();

    // Duplicate object id rejected before uploading any external bytes.
    let (mut dup_batch, _) = make_chunk_publication(1, 0x71);
    let dup_loc = dup_batch.objects[0];
    dup_batch.objects.push(dup_loc);
    assert_eq!(
        backend.prepare_publication(&dup_batch).unwrap_err(),
        PersistenceError::Malformed
    );
    assert_eq!(ext.total_ops(), 0);

    // Mismatched bases / depths lengths are rejected before upload.
    let (mut bad_bases, _) = make_chunk_publication(10, 0x7a);
    bad_bases.bases = vec![None, None];
    assert_eq!(
        validate_publication(&bad_bases, cat.publication_bytes()),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(
        backend.prepare_publication(&bad_bases).unwrap_err(),
        PersistenceError::Malformed
    );
    let (mut bad_depths, _) = make_chunk_publication(11, 0x7b);
    bad_depths.depths = vec![0, 1];
    assert_eq!(
        validate_publication(&bad_depths, cat.publication_bytes()),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(ext.total_ops(), 0);

    // release_ordinals overlapping inode_values is rejected before upload.
    let (mut overlap_ord, _) = make_chunk_publication(12, 0x7c);
    overlap_ord.inode_values.push(InodeValueRow {
        ordinal: 5,
        value: [0u8; 73],
    });
    overlap_ord.release_ordinals = Some((4, 3));
    assert_eq!(
        validate_publication(&overlap_ord, cat.publication_bytes()),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(
        backend.prepare_publication(&overlap_ord).unwrap_err(),
        PersistenceError::Malformed
    );
    assert_eq!(ext.total_ops(), 0);

    // Key failure on the second pack in a batch leaves 0 uploads issued.
    let (p1, _) = make_chunk_publication(20, 0x7d);
    let (p2, _) = make_chunk_publication(21, 0x7e);
    let two_pack = Publication {
        packs: vec![p1.packs[0].clone(), p2.packs[0].clone()],
        objects: vec![p1.objects[0], p2.objects[0]],
        ..Publication::default()
    };
    *ext.fail_key_for_pack_id.lock().unwrap() = Some(21);
    assert_eq!(
        backend.prepare_publication(&two_pack).unwrap_err(),
        PersistenceError::Malformed
    );
    assert_eq!(ext.create_calls.lock().unwrap().len(), 0);
    *ext.fail_key_for_pack_id.lock().unwrap() = None;

    // Duplicate derived external keys across two distinct packs leave 0 uploads issued.
    *ext.force_key.lock().unwrap() =
        Some(ExternalPackKey::new("dup/same.lfpack".to_owned()).unwrap());
    assert_eq!(
        backend.prepare_publication(&two_pack).unwrap_err(),
        PersistenceError::Malformed
    );
    assert_eq!(ext.create_calls.lock().unwrap().len(), 0);
    *ext.force_key.lock().unwrap() = None;

    // Missing delta base refuses catalog registration atomically.
    let (mut missing_base, id) = make_chunk_publication(2, 0x72);
    missing_base.objects[0].base = Some(ObjectId::from_bytes(&[0xee; 32]).unwrap());
    assert!(matches!(
        backend.publish(&missing_base),
        Err(PersistenceError::Refused { .. })
    ));
    assert!(!cat.snapshot_state().objects.contains_key(&id));
    assert!(!cat.snapshot_state().packs.contains_key(&2));

    // Truncated external range read is rejected as Malformed.
    let (ok_batch, _) = make_chunk_publication(3, 0x73);
    backend.publish(&ok_batch).unwrap();
    *ext.truncate_next_range.lock().unwrap() = true;
    assert_eq!(
        backend.read_scoped_pack(3, &mut WholePlan),
        Err(PersistenceError::Malformed)
    );
}

#[test]
fn competing_writer_first_wins_and_collision_is_rejected() {
    let ext = StoredExternal::new("compete");
    let cat = TestCatalog::new(LayoutMode::Hybrid, Some(ext.store_id));
    let writer_a = Arc::new(CatalogBackend::new(cat.clone(), ext.clone()).unwrap());
    let writer_b = Arc::new(CatalogBackend::new(cat.clone(), ext.clone()).unwrap());
    let data = sample_data(128_000, 99);

    let root_a = save_payload(&Storage::new(writer_a.clone()).unwrap(), &data);
    let root_b = save_payload(&Storage::new(writer_b.clone()).unwrap(), &data);
    assert_eq!(root_a, root_b);

    let (mut conflict, _) = make_chunk_publication(999, 0x88);
    let winner_id = *cat.snapshot_state().objects.keys().next().unwrap();
    conflict.objects[0].object_id = winner_id;
    let published = writer_b.publish(&conflict).unwrap();
    assert_eq!(published.lost, vec![winner_id]);

    let obj_bytes = layerfs_content::object::encode_bytes_object(b"collision-body").unwrap();
    let candidate = layerfs_content::FinalizedObject::new(ObjectRole::Chunk, obj_bytes).unwrap();
    let candidate_id = candidate.id();
    let (mut seed_bad, _) = make_chunk_publication(1000, 0x89);
    seed_bad.objects[0].object_id = candidate_id;
    seed_bad.objects[0].canonical_length = candidate.canonical().len() + 1;
    writer_a.publish(&seed_bad).unwrap();

    let storage_b = Storage::new(writer_b).unwrap();
    let save = storage_b.begin_save().unwrap();
    let finish = save
        .accept(candidate)
        .and_then(|()| save.finish().map(|_| ()));
    assert!(matches!(finish, Err(StorageError::Collision { .. })));
}

#[test]
fn seeded_random_key_oracle_and_fault_injected_state_machine() {
    let mut rng = SplitMix64(0x5250_0001);

    // 1) >= 1,000 randomized ExternalPackKey inputs checked against the independent oracle.
    let alphabet: &[char] = &[
        'a', 'Z', '0', '9', '.', '_', '-', '/', ' ', '?', '#', '%', '\\', '\n', 'é',
    ];
    for case in 0..1_200 {
        let len = if case % 25 == 0 {
            MAX_EXTERNAL_PACK_KEY_BYTES + rng.gen_range(8)
        } else {
            rng.gen_range(40)
        };
        let mut raw = String::new();
        for _ in 0..len {
            if case % 5 == 0 {
                // Bias toward valid-looking paths so accepted and rejected cases both appear.
                let safe = [b'a', b'b', b'0', b'.', b'_', b'-', b'/'];
                raw.push(safe[rng.gen_range(safe.len())] as char);
            } else {
                raw.push(alphabet[rng.gen_range(alphabet.len())]);
            }
        }
        let expected = key_oracle_accepts(&raw);
        let actual = ExternalPackKey::new(raw.clone()).is_ok();
        assert_eq!(
            actual, expected,
            "case {case} key oracle mismatch on {raw:?}"
        );
    }

    // 2) Randomized multi-step publish/read sequences across Inline/Hybrid/AllExternal with faults.
    for (mode, label) in [
        (LayoutMode::Inline, "rand-inline"),
        (LayoutMode::Hybrid, "rand-hybrid"),
        (LayoutMode::AllExternal, "rand-ext"),
    ] {
        let ext = StoredExternal::new(label);
        let store_id = if matches!(mode, LayoutMode::Inline) {
            None
        } else {
            Some(ext.store_id)
        };
        let cat = TestCatalog::new(mode, store_id);
        let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
        let mut committed_packs: BTreeMap<i64, Vec<u8>> = BTreeMap::new();
        let mut next_id = 1i64;

        for step in 0..40u8 {
            let is_meta = rng.gen_range(2) == 0;
            let pack_id = next_id;
            next_id += 1;
            let tag = step.wrapping_mul(7).wrapping_add(1);
            let (batch, obj_id) = if is_meta {
                make_metadata_publication(pack_id, tag)
            } else {
                make_chunk_publication(pack_id, tag)
            };
            let placed_external = matches!(
                cat.placement(batch.packs[0].info()),
                PackPlacement::External
            );
            let fault = rng.gen_range(6);
            match fault {
                0 if placed_external => {
                    *ext.lost_ack_after_write.lock().unwrap() = Some(PersistenceError::Uncertain);
                    assert_eq!(backend.publish(&batch), Err(PersistenceError::Uncertain));
                    let mut loc = Vec::new();
                    backend.locate(&[obj_id], &mut loc).unwrap();
                    assert!(loc.is_empty());
                }
                1 if placed_external => {
                    let key = ext.key_for(batch.packs[0].info());
                    let mut bad = batch.packs[0].body().as_ref().clone();
                    *bad.last_mut().unwrap() ^= 0x5a;
                    ext.objects
                        .lock()
                        .unwrap()
                        .insert(key.as_str().to_owned(), bad);
                    assert_eq!(backend.publish(&batch), Err(PersistenceError::Malformed));
                    assert!(!cat.snapshot_state().packs.contains_key(&pack_id));
                }
                2 => {
                    cat.state
                        .lock()
                        .unwrap()
                        .fail_register
                        .push_back(PersistenceError::Busy);
                    assert_eq!(backend.publish(&batch), Err(PersistenceError::Busy));
                    assert!(!cat.snapshot_state().packs.contains_key(&pack_id));
                }
                3 if placed_external => {
                    let key = ext.key_for(batch.packs[0].info());
                    ext.objects.lock().unwrap().insert(
                        key.as_str().to_owned(),
                        batch.packs[0].body().as_ref().clone(),
                    );
                    *ext.oversize_next_read.lock().unwrap() = true;
                    assert_eq!(backend.publish(&batch), Err(PersistenceError::Malformed));
                    assert!(!cat.snapshot_state().packs.contains_key(&pack_id));
                }
                _ => {
                    backend.publish(&batch).unwrap();
                    committed_packs.insert(pack_id, batch.packs[0].body().as_ref().clone());
                }
            }

            // Probe one random committed pack (or missing id) on every step.
            let mut out = Vec::new();
            if rng.gen_range(5) == 0 {
                assert_eq!(
                    backend.read_packs(&[pack_id + 10_000], &mut out),
                    Err(PersistenceError::Missing)
                );
            } else if let Some((&cid, expected_body)) = committed_packs
                .iter()
                .nth(rng.gen_range(committed_packs.len().max(1)))
            {
                backend.read_packs(&[cid], &mut out).unwrap();
                assert_eq!(out[0].body(), expected_body.as_slice());
            }
        }
        assert!(
            !committed_packs.is_empty(),
            "{label} must commit packs under randomized faults"
        );
    }
}
