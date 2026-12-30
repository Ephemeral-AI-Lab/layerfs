//! Contract tests for `PackCatalog`, `ExternalPackStore`, `ConfirmedExternalPack`
//! and `CatalogBackend` covering inline, hybrid and all-external layouts plus
//! every write/read failure mode required by layerfs-project#525.

use layerfs_content::{construct_bytes, read_range, ObjectId, ObjectRole};
use layerfs_storage::{
    error::StorageError,
    location::{InodeValueRow, LocatedObject, ObjectLocation, PackDomain, PackInfo, SignatureRow},
    pack::{assemble, build_group, layout::PackLane},
    policy::{StoragePolicy, DEPENDENCY_PACK_CACHE_BYTES, READ_OBJECT_LIMIT},
    port::*,
    Storage,
};
use layerfs_telemetry::timer::Timing;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct StoredExternal {
    prefix: String,
    instance_hex: String,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    create_calls: Arc<Mutex<Vec<String>>>,
    read_calls: Arc<Mutex<Vec<String>>>,
    range_calls: Arc<Mutex<Vec<(String, PackRange)>>>,
    /// When set, the next `create_if_absent` writes the bytes and returns this error.
    lost_ack_after_write: Arc<Mutex<Option<PersistenceError>>>,
    /// When set, the next `create_if_absent` returns this error without writing.
    fail_before_write: Arc<Mutex<Option<PersistenceError>>>,
    /// When set, the next `read_range` returns a truncated slice.
    truncate_next_range: Arc<Mutex<bool>>,
}

impl StoredExternal {
    fn new(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_owned(),
            instance_hex: "0123456789abcdef0123456789abcdef".to_owned(),
            objects: Arc::new(Mutex::new(BTreeMap::new())),
            create_calls: Arc::new(Mutex::new(Vec::new())),
            read_calls: Arc::new(Mutex::new(Vec::new())),
            range_calls: Arc::new(Mutex::new(Vec::new())),
            lost_ack_after_write: Arc::new(Mutex::new(None)),
            fail_before_write: Arc::new(Mutex::new(None)),
            truncate_next_range: Arc::new(Mutex::new(false)),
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
    fn pack_key(&self, info: PackInfo) -> Result<ExternalPackKey, PersistenceError> {
        ExternalPackKey::for_pack(&self.prefix, &self.instance_hex, info)
    }

    fn create_if_absent(
        &self,
        key: &ExternalPackKey,
        body: &[u8],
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
        if let Some(err) = self.lost_ack_after_write.lock().unwrap().take() {
            return Err(err);
        }
        Ok(outcome)
    }

    fn read_pack(&self, key: &ExternalPackKey) -> Result<Vec<u8>, PersistenceError> {
        self.read_calls
            .lock()
            .unwrap()
            .push(key.as_str().to_owned());
        self.objects
            .lock()
            .unwrap()
            .get(key.as_str())
            .cloned()
            .ok_or(PersistenceError::Missing)
    }

    fn read_range(
        &self,
        key: &ExternalPackKey,
        range: PackRange,
    ) -> Result<Vec<u8>, PersistenceError> {
        self.range_calls
            .lock()
            .unwrap()
            .push((key.as_str().to_owned(), range));
        let bytes = self
            .objects
            .lock()
            .unwrap()
            .get(key.as_str())
            .cloned()
            .ok_or(PersistenceError::Missing)?;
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
    fail_register: VecDeque<PersistenceError>,
    lost_ack_after_register: bool,
    /// When true, `register` checks that every non-`None` delta base exists
    /// in the catalog or in this same batch (atomic dependency check).
    enforce_bases: bool,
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
            fail_register: VecDeque::new(),
            lost_ack_after_register: false,
            enforce_bases: true,
        }
    }
}

#[derive(Clone)]
struct TestCatalog {
    mode: LayoutMode,
    state: Arc<Mutex<CatalogState>>,
}

#[derive(Clone, Copy)]
enum LayoutMode {
    Inline,
    Hybrid,
    AllExternal,
}

impl TestCatalog {
    fn new(mode: LayoutMode) -> Self {
        Self {
            mode,
            state: Arc::new(Mutex::new(CatalogState::default())),
        }
    }

    fn snapshot_state(&self) -> CatalogState {
        self.state.lock().unwrap().clone()
    }
}

impl PackCatalog for TestCatalog {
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
            let entry = state.packs.get(id).ok_or(PersistenceError::Missing)?;
            let loc = match entry {
                RecordedPack::Inline { .. } => CatalogPackLocation::Inline,
                RecordedPack::External { info, key, .. } => CatalogPackLocation::External {
                    info: *info,
                    key: key.clone(),
                },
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
        let state = self.state.lock().unwrap();
        out.clear();
        for id in ids {
            match state.packs.get(id) {
                Some(RecordedPack::Inline { info, body }) => {
                    out.push(PersistedPack::authenticate(*info, body.as_ref().clone())?);
                }
                _ => return Err(PersistenceError::Missing),
            }
        }
        assert!(out.iter().map(|p| p.body().len()).sum::<usize>() <= DEPENDENCY_PACK_CACHE_BYTES);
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
        batch.validate(self.publication_bytes())?;
        let mut state = self.state.lock().unwrap();
        state.register_calls += 1;
        if let Some(err) = state.fail_register.pop_front() {
            return Err(err);
        }
        let mut next = state.clone();
        for pack in &batch.inline_packs {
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
        for pack in &batch.external_packs {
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
        let batch_ids: BTreeSet<ObjectId> = batch.objects.iter().map(|o| o.object_id).collect();
        for row in &batch.objects {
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
        for row in &batch.inode_values {
            if next.values.insert(row.ordinal, row.value).is_some() {
                return Err(PersistenceError::Malformed);
            }
            next.next_ordinal = next.next_ordinal.max(u64::from(row.ordinal) + 1);
        }
        for row in &batch.signatures {
            if !next.objects.contains_key(&row.object_id) {
                return Err(PersistenceError::Malformed);
            }
            next.signatures.insert(row.slot, *row);
        }
        if let Some((first, count)) = batch.release_ordinals {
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
}

#[test]
fn inline_hybrid_and_all_external_share_tree_ids_and_reads() {
    let data = sample_data(600_000, 11);

    let inline_ext = StoredExternal::new("unused");
    let inline_cat = TestCatalog::new(LayoutMode::Inline);
    let inline_backend = Arc::new(CatalogBackend::new(inline_cat, inline_ext.clone()));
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
        let cat = TestCatalog::new(mode);
        let backend = Arc::new(CatalogBackend::new(cat.clone(), ext.clone()));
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
fn same_key_race_accepts_matching_bytes_and_rejects_mismatch() {
    let ext = StoredExternal::new("race");
    let cat = TestCatalog::new(LayoutMode::Hybrid);
    let backend = CatalogBackend::new(cat.clone(), ext.clone());
    let (batch, id) = make_chunk_publication(1, 0x33);
    let pack = &batch.packs[0];
    let key = ext.key_for(pack.info());

    // Pre-seed identical bytes: AlreadyExists verifies equality and registers.
    ext.objects
        .lock()
        .unwrap()
        .insert(key.as_str().to_owned(), pack.body().as_ref().clone());
    let published = backend.publish(&batch).unwrap();
    assert!(published.lost.is_empty());
    assert_eq!(ext.create_calls.lock().unwrap().len(), 1);
    assert_eq!(ext.read_calls.lock().unwrap().len(), 1);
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
}

#[test]
fn lost_upload_ack_and_crash_before_register_leave_no_dangling_reference() {
    let ext = StoredExternal::new("fault");
    let cat = TestCatalog::new(LayoutMode::Hybrid);
    let backend = CatalogBackend::new(cat.clone(), ext.clone());

    // Baseline committed object that must remain untouched.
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
    // Unregistered bucket bytes are invisible through catalog locate/read.
    let mut found = Vec::new();
    backend.locate(&[lost_id], &mut found).unwrap();
    assert!(found.is_empty());
    let mut packs = Vec::new();
    assert_eq!(
        backend.read_packs(&[2], &mut packs),
        Err(PersistenceError::Missing)
    );

    // A later independent attempt hitting the same key verifies exact bytes and succeeds.
    let published = backend.publish(&lost_batch).unwrap();
    assert!(published.lost.is_empty());
    assert!(cat.snapshot_state().objects.contains_key(&lost_id));

    // 2) Crash between upload confirmation and catalog registration.
    let (orphan_batch, orphan_id) = make_chunk_publication(3, 0x30);
    let objects_before = ext.object_count();
    let _prepared = backend.prepare_publication(&orphan_batch).unwrap();
    // Simulate process exit by dropping `_prepared` without calling `register`.
    assert_eq!(ext.object_count(), objects_before + 1);
    assert!(!cat.snapshot_state().objects.contains_key(&orphan_id));
    assert!(!cat.snapshot_state().packs.contains_key(&3));
    assert!(cat.snapshot_state().objects.contains_key(&base_id));

    // Verify existing committed pack still reads cleanly.
    backend.read_packs(&[1], &mut packs).unwrap();
    assert_eq!(packs.len(), 1);
}

#[test]
fn lost_catalog_reply_does_not_replay_and_reopened_reader_resolves_commit() {
    let ext = StoredExternal::new("reply-loss");
    let cat = TestCatalog::new(LayoutMode::AllExternal);
    let backend = Arc::new(CatalogBackend::new(cat.clone(), ext.clone()));
    let (batch, id) = make_chunk_publication(1, 0x55);

    cat.state.lock().unwrap().lost_ack_after_register = true;
    assert_eq!(backend.publish(&batch), Err(PersistenceError::Uncertain));
    assert_eq!(
        cat.snapshot_state().register_calls,
        1,
        "must not replay register"
    );
    assert_eq!(ext.object_count(), 1, "must not delete external pack");

    // Reopen fresh handle over the same catalog + external store.
    let reopened = CatalogBackend::new(cat.clone(), ext.clone());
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
    let cat = TestCatalog::new(LayoutMode::Hybrid);
    let backend = CatalogBackend::new(cat.clone(), ext.clone());
    let (batch, id) = make_chunk_publication(1, 0x66);

    let prepared = backend.prepare_publication(&batch).unwrap();
    assert_eq!(ext.create_calls.lock().unwrap().len(), 1);

    // Simulated fused attempt loses race before commit; fallback registers same prepared batch.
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
fn invalid_batch_never_uploads_and_missing_base_or_truncated_range_fails() {
    let ext = StoredExternal::new("invalid");
    let cat = TestCatalog::new(LayoutMode::AllExternal);
    let backend = CatalogBackend::new(cat.clone(), ext.clone());

    // Duplicate object id rejected before uploading any external bytes.
    let (mut dup_batch, _) = make_chunk_publication(1, 0x71);
    let dup_loc = dup_batch.objects[0];
    dup_batch.objects.push(dup_loc);
    assert!(matches!(
        backend.prepare_publication(&dup_batch),
        Err(PersistenceError::Malformed)
    ));
    assert_eq!(ext.total_ops(), 0);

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
    let cat = TestCatalog::new(LayoutMode::Hybrid);
    let writer_a = Arc::new(CatalogBackend::new(cat.clone(), ext.clone()));
    let writer_b = Arc::new(CatalogBackend::new(cat.clone(), ext.clone()));
    let data = sample_data(128_000, 99);

    let root_a = save_payload(&Storage::new(writer_a.clone()).unwrap(), &data);
    let root_b = save_payload(&Storage::new(writer_b.clone()).unwrap(), &data);
    assert_eq!(root_a, root_b);

    // Competing batch with identical object_id but mismatched canonical_length loses.
    let (mut conflict, _) = make_chunk_publication(999, 0x88);
    let winner_id = *cat.snapshot_state().objects.keys().next().unwrap();
    conflict.objects[0].object_id = winner_id;
    let published = writer_b.publish(&conflict).unwrap();
    assert_eq!(published.lost, vec![winner_id]);

    // Pre-seed mismatched canonical_length for a new object, then Save must refuse Collision.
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
