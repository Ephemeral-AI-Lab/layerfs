//! Public-API randomized `RefModel` equivalence test for `CanonicalCache`, plus
//! probation transitions, competing normal/speculative fills, and `SharedSlice`
//! retention across eviction (#1958).
use crate::common;
use layerfs_content::filesystem::tree::attribute::{
    build_attribute_tree, emit_value, AttributeEntry, AttributeKey, PortableMetadata,
};
use layerfs_content::filesystem::{
    build_filesystem, scope_for_seed, DirectoryUpdate, FilesystemInput, FilesystemObjects,
    FilesystemResources, FilesystemRootId, InodeUpdate,
};
use layerfs_content::object::codec::encode_bytes_object;
use layerfs_content::object::inode_leaf::{InodeKind, InodeMetadata, InodeValue};
use layerfs_content::policy::WHOLE_FILE_CANONICAL_OVERHEAD;
use layerfs_content::{
    AuthenticatedObjects, ContentError, ContentResult, FinalizedConsumer, FinalizedObject, ObjectId,
};
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient, FileLengths, SiblingReads};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Barrier, Mutex,
};

const MIB: usize = 1024 * 1024;
const ALLOWANCE: usize = 4 * MIB;
const OBJECT_CHARGE: usize = 256;
const LENGTH_CHARGE: usize = 8 + 256;
const PORTABLE_CHARGE: usize = 16 + 256;
const GHOST_LIMIT: usize = 4_096;
const GHOST_CHARGE: usize = 32;

#[derive(Clone, Default)]
struct MemStore {
    objects: Arc<Mutex<BTreeMap<ObjectId, Vec<u8>>>>,
    lengths: Arc<Mutex<BTreeMap<ObjectId, u64>>>,
    demands: Arc<AtomicU64>,
}

impl AuthenticatedObjects for MemStore {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.demands.fetch_add(ids.len() as u64, Ordering::Relaxed);
        let map = self.objects.lock().unwrap();
        ids.iter()
            .map(|id| map.get(id).cloned().ok_or(ContentError::MissingObject))
            .collect()
    }
}

impl FileLengths for MemStore {
    fn file_length(&self, id: ObjectId) -> layerfs_vfs::WorkspaceResult<u64> {
        self.lengths
            .lock()
            .unwrap()
            .get(&id)
            .copied()
            .ok_or(ContentError::MissingObject.into())
    }
    fn file_lengths(&self, ids: &[ObjectId]) -> layerfs_vfs::WorkspaceResult<Vec<u64>> {
        let map = self.lengths.lock().unwrap();
        ids.iter()
            .map(|id| {
                map.get(id)
                    .copied()
                    .ok_or(ContentError::MissingObject.into())
            })
            .collect()
    }
}

impl FinalizedConsumer for MemStore {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.objects
            .lock()
            .unwrap()
            .insert(object.id(), object.canonical().to_vec());
        Ok(())
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Debug)]
enum Key {
    Obj(ObjectId),
    Len(ObjectId),
}

struct RefModel {
    cap: usize,
    charged: usize,
    clk: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
    redemands: u64,
    norm: BTreeMap<Key, (usize, u64, bool)>,
    order: BTreeMap<u64, Key>,
    ghosts: BTreeSet<ObjectId>,
    gorder: VecDeque<ObjectId>,
}

impl RefModel {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            charged: 0,
            clk: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
            redemands: 0,
            norm: BTreeMap::new(),
            order: BTreeMap::new(),
            ghosts: BTreeSet::new(),
            gorder: VecDeque::new(),
        }
    }
    fn touch(&mut self, k: Key) {
        if let Some(entry) = self.norm.get_mut(&k) {
            self.order.remove(&entry.1);
            self.clk += 1;
            entry.1 = self.clk;
            self.order.insert(self.clk, k);
        }
    }
    fn take_ghost(&mut self, id: ObjectId) -> bool {
        if self.ghosts.remove(&id) {
            self.charged -= GHOST_CHARGE;
            while self
                .gorder
                .front()
                .is_some_and(|f| !self.ghosts.contains(f))
            {
                self.gorder.pop_front();
            }
            return true;
        }
        false
    }
    fn make_room(&mut self, need: usize) {
        while self.charged > self.cap - need {
            let Some((_, k)) = self.order.pop_first() else {
                let Some(g) = self.gorder.pop_front() else {
                    break;
                };
                if self.ghosts.remove(&g) {
                    self.charged -= GHOST_CHARGE;
                }
                continue;
            };
            let (c, _, meta) = self.norm.remove(&k).unwrap();
            self.charged -= c;
            self.evictions += 1;
            if let Key::Obj(id) = k {
                if meta && self.ghosts.insert(id) {
                    self.gorder.push_back(id);
                    self.charged += GHOST_CHARGE;
                    while self.gorder.len() > GHOST_LIMIT {
                        let old = self.gorder.pop_front().unwrap();
                        if self.ghosts.remove(&old) {
                            self.charged -= GHOST_CHARGE;
                        }
                    }
                }
            }
        }
    }
    fn admit_norm(&mut self, k: Key, charge: usize, meta: bool) {
        if charge > self.cap || self.norm.contains_key(&k) {
            return;
        }
        if let Key::Obj(id) = k {
            self.take_ghost(id);
        }
        self.make_room(charge);
        self.clk += 1;
        self.charged += charge;
        self.norm.insert(k, (charge, self.clk, meta));
        self.order.insert(self.clk, k);
    }
}

fn make_body(tag: u32, len: usize, meta: bool) -> (ObjectId, Vec<u8>) {
    let mut raw = vec![0x5Au8; len];
    raw[..4].copy_from_slice(&tag.to_le_bytes());
    let bytes = if meta {
        encode_bytes_object(&raw).unwrap()
    } else {
        raw
    };
    (ObjectId::for_bytes(&bytes), bytes)
}

#[test]
fn ref_model_matches_public_cache_state_and_ghosts_across_3000_steps() {
    let store = MemStore::default();
    let pool: Vec<_> = (0..96u32)
        .map(|i| {
            let meta = i % 2 == 0;
            let len = if meta {
                96 * 1024
            } else {
                64 * 1024 + (i as usize % 4) * 32 * 1024
            };
            let (id, bytes) = make_body(i, len, meta);
            store.objects.lock().unwrap().insert(id, bytes.clone());
            (id, bytes, meta)
        })
        .collect();
    let len_ids: Vec<_> = (0..48u64)
        .map(|i| {
            let id = ObjectId::for_bytes(&i.to_le_bytes());
            store.lengths.lock().unwrap().insert(id, i + 1);
            id
        })
        .collect();

    let cache = Arc::new(CanonicalCache::new(ALLOWANCE));
    let client = CanonicalClient::with_cache(
        Arc::new(store.clone()),
        Some(Arc::new(store.clone())),
        Arc::clone(&cache),
    );
    let mut m = RefModel::new(ALLOWANCE);
    let mut rng = 0x1958_cafe_babe_u64;
    let mut next = || {
        rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        rng >> 32
    };
    let mut held: Option<(ObjectId, Arc<Vec<u8>>, Vec<u8>)> = None;

    for step in 0..3_000u32 {
        let r = next() as usize;
        match (r >> 12) % 5 {
            0..=1 => {
                let (id, ref bytes, meta) = pool[r % pool.len()];
                let got = client.read_canonical_shared(id).unwrap();
                assert_eq!(got.as_slice(), bytes.as_slice(), "step {step}");
                if m.norm.contains_key(&Key::Obj(id)) {
                    m.hits += 1;
                    m.touch(Key::Obj(id));
                } else {
                    m.misses += 1;
                    if m.take_ghost(id) {
                        m.redemands += 1;
                    }
                    m.admit_norm(Key::Obj(id), bytes.len() + OBJECT_CHARGE, meta);
                }
                if step % 97 == 0 {
                    held = Some((id, Arc::clone(&got), bytes.clone()));
                }
            }
            2 => {
                // Over-limit read_canonical_shared_batch_within returns error and leaves state unchanged.
                let (id, ref bytes, _) = pool[r % pool.len()];
                let before = cache.diagnostics().unwrap();
                let limit = bytes.len() - 1;
                let res = Timing::disabled("t", |scope| {
                    client.read_canonical_shared_batch_within(&[id], limit, scope.child("within"))
                })
                .0;
                assert!(
                    matches!(
                        res,
                        Err(ContentError::BoundedCapacityExceeded { .. }
                            | ContentError::ObjectLimitExceeded { .. })
                    ),
                    "step {step}: {res:?}"
                );
                let after = cache.diagnostics().unwrap();
                let ghost_taken = if !m.norm.contains_key(&Key::Obj(id)) {
                    m.misses += 1;
                    if m.take_ghost(id) {
                        m.redemands += 1;
                        GHOST_CHARGE
                    } else {
                        0
                    }
                } else {
                    0
                };
                assert_eq!(
                    after.charged_cache_bytes,
                    before.charged_cache_bytes - ghost_taken
                );
                assert_eq!(after.cached_objects, before.cached_objects);
                assert_eq!(after.evictions, before.evictions);
            }
            3 => {
                // cached_canonical_batch respects remaining byte limit and never fetches.
                let (id, ref bytes, _) = pool[r % pool.len()];
                let rem = if r & 1 == 0 {
                    bytes.len()
                } else {
                    bytes.len() - 1
                };
                let got = client.cached_canonical_batch(&[id], rem).unwrap();
                let expect_hit = m.norm.contains_key(&Key::Obj(id)) && bytes.len() <= rem;
                assert_eq!(got[0].is_some(), expect_hit, "cached step {step}");
                if expect_hit {
                    m.hits += 1;
                    m.touch(Key::Obj(id));
                }
            }
            _ => {
                let lid = len_ids[r % len_ids.len()];
                let _ = client.file_length(lid).unwrap();
                if m.norm.contains_key(&Key::Len(lid)) {
                    m.touch(Key::Len(lid));
                } else {
                    m.admit_norm(Key::Len(lid), LENGTH_CHARGE, false);
                }
            }
        }
        if step % 20 == 0 {
            let work = cache.diagnostics().unwrap();
            assert_eq!(work.charged_cache_bytes, m.charged, "charged step {step}");
            assert_eq!(
                work.cached_objects + work.file_lengths + work.portable_metadata,
                m.norm.len(),
                "entries step {step}"
            );
            assert_eq!(work.cache_hits, m.hits, "hits step {step}");
            assert_eq!(work.cache_misses, m.misses, "misses step {step}");
            assert_eq!(work.evictions, m.evictions, "evictions step {step}");
            assert_eq!(
                work.metadata_redemands, m.redemands,
                "redemands step {step}"
            );
            if let Some((_, ref arc, ref expected)) = held {
                assert_eq!(arc.as_slice(), expected.as_slice());
            }
        }
    }
    assert!(m.redemands > 0, "expected metadata ghost redemands");
    assert!(m.evictions > 0, "expected normal evictions");

    // Verify portable metadata charge accounting directly via BaseView::stat.
    let f = common::fixture_with(vec![1, 2, 3, 4]);
    let p_cache = Arc::new(CanonicalCache::new(ALLOWANCE));
    let p_client = Arc::new(CanonicalClient::with_cache(
        Arc::new(f.store.clone()),
        Some(Arc::new(f.store.clone())),
        Arc::clone(&p_cache),
    ));
    let base = BaseView::open(p_client, f.root, f.scope).unwrap();
    let _ = base.stat(8).unwrap();
    let w1 = p_cache.diagnostics().unwrap();
    assert_eq!(w1.portable_metadata, 1);
    assert!(w1.charged_cache_bytes >= PORTABLE_CHARGE);
    let _ = base.stat(8).unwrap();
    let w2 = p_cache.diagnostics().unwrap();
    assert_eq!(w2.portable_metadata_reads, w1.portable_metadata_reads);
}

type HookFn = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
struct HookSiblings {
    store: MemStore,
    hook: Arc<Mutex<Option<HookFn>>>,
}

impl SiblingReads for HookSiblings {
    fn read_siblings(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        if let Some(cb) = self.hook.lock().unwrap().take() {
            cb();
        }
        let map = self.store.objects.lock().unwrap();
        Ok(ids
            .iter()
            .map(|id| map.get(id).cloned().ok_or(ContentError::MissingObject))
            .collect())
    }
}

fn small_files_fixture(
    count: usize,
    file_size: usize,
) -> (
    MemStore,
    FilesystemRootId,
    layerfs_content::filesystem::InodeScope,
    Vec<(u64, ObjectId)>,
) {
    let store = MemStore::default();
    let scope = scope_for_seed([0x58; 32]);
    let make_meta = |s: &MemStore, kind: InodeKind, salt: i64| {
        let mut sink = s.clone();
        let mut objects = FilesystemObjects::new(s, &mut sink);
        let pm = PortableMetadata {
            mode: if kind == InodeKind::Directory {
                0o755
            } else {
                0o644
            },
            mtime_seconds: salt,
            mtime_nanoseconds: 0,
        };
        let mode = emit_value(&mut objects, &pm.mode_bytes(kind).unwrap()).unwrap();
        let mtime = emit_value(&mut objects, &pm.mtime_bytes().unwrap()).unwrap();
        build_attribute_tree(
            &mut objects,
            [
                Ok(AttributeEntry {
                    key: AttributeKey::new("portable".into(), b"mode".to_vec()).unwrap(),
                    value_root: mode,
                }),
                Ok(AttributeEntry {
                    key: AttributeKey::new("portable".into(), b"mtime".to_vec()).unwrap(),
                    value_root: mtime,
                }),
            ]
            .into_iter(),
        )
        .unwrap()
        .0
    };
    let dir_meta = make_meta(&store, InodeKind::Directory, 1);
    let mut inodes = vec![InodeUpdate {
        serial: 1,
        value: InodeValue {
            kind: InodeKind::Directory,
            metadata_root: InodeMetadata::Root(dir_meta),
            content_root: ObjectId::for_bytes(b"root-dir"),
            namespace_ref_count: 1,
        },
    }];
    let mut changes = Vec::new();
    let mut files = Vec::new();
    let mut new_inodes = vec![1u64];
    let policy = layerfs_content::ConstructionPolicy::frozen_default();
    for i in 0..count {
        let serial = 10 + i as u64;
        let mut raw = vec![0x33u8; file_size];
        raw[..8].copy_from_slice(&serial.to_le_bytes());
        let mut sink = store.clone();
        let root = Timing::disabled("small", |sc| {
            layerfs_content::construct_bytes(
                policy,
                &policy.capacities(),
                &raw,
                &mut sink,
                sc.child("c"),
            )
        })
        .0
        .unwrap()
        .root;
        assert!(
            store.objects.lock().unwrap().get(&root).unwrap().len()
                <= file_size + WHOLE_FILE_CANONICAL_OVERHEAD
        );
        store.lengths.lock().unwrap().insert(root, file_size as u64);
        let fmeta = make_meta(&store, InodeKind::RegularFile, i as i64);
        inodes.push(InodeUpdate {
            serial,
            value: InodeValue {
                kind: InodeKind::RegularFile,
                metadata_root: InodeMetadata::Root(fmeta),
                content_root: root,
                namespace_ref_count: 1,
            },
        });
        new_inodes.push(serial);
        changes.push((
            layerfs_content::filesystem::PathName::new(&format!("f{i:03}")).unwrap(),
            Some(serial),
        ));
        files.push((serial, root));
    }
    let directories = vec![DirectoryUpdate { parent: 1, changes }];
    let mut sink = store.clone();
    let mut objects = FilesystemObjects::new(&store, &mut sink);
    let input = FilesystemInput {
        base: None,
        scope,
        root_serial: 1,
        directories: &directories,
        inodes: &inodes,
        new_inodes: &new_inodes,
        resources: FilesystemResources::default(),
    };
    let root = build_filesystem(&mut objects, &input, None).unwrap().root;
    (store, root, scope, files)
}

#[test]
fn probation_transitions_competing_fills_and_shared_slice_survival() {
    let (store, root, scope, files) = small_files_fixture(360, 8192);
    let cache = Arc::new(CanonicalCache::new(ALLOWANCE));
    let hook = Arc::new(Mutex::new(None));
    let client = Arc::new(
        CanonicalClient::with_cache(
            Arc::new(store.clone()),
            Some(Arc::new(store.clone())),
            Arc::clone(&cache),
        )
        .with_sibling_reads(Arc::new(HookSiblings {
            store: store.clone(),
            hook: Arc::clone(&hook),
        })),
    );
    let base = BaseView::open(Arc::clone(&client), root, scope).unwrap();
    for &(serial, id) in &files {
        let _ = base.stat(serial).unwrap();
        let _ = client.file_length(id).unwrap();
    }
    // First 3 sequential reads stay solo; 4th triggers Runs prefetch into probation.
    let mut kept_slice = None;
    for (i, &(serial, _)) in files.iter().enumerate().take(4) {
        let s = base.plan_read(serial, 0, 128).unwrap().shared().unwrap();
        if i == 3 {
            kept_slice = Some(s);
        }
    }
    let after_run = cache.diagnostics().unwrap();
    assert!(
        after_run.cached_objects > 4,
        "expected prefetched siblings: {after_run:?}"
    );

    // First Demand hit on sibling 4 marks used; second promotes to normal LRU.
    let sib4 = files[4].1;
    let body4 = client.read_canonical_shared(sib4).unwrap();
    let body4_copy = body4.as_ref().clone();
    let _ = client.read_canonical_shared(sib4).unwrap();

    // Fill ~2.5 MiB of normal objects so the cache reaches 4 MiB, then stream
    // sequential small files (> 1 MiB probation limit) so FIFO evicts unread
    // siblings while promoted sib4 survives in normal LRU.
    for i in 0..10u32 {
        let (id, bytes) = make_body(500 + i, 256 * 1024, false);
        store.objects.lock().unwrap().insert(id, bytes);
        let _ = client.read_canonical(id).unwrap();
    }
    let _ = client.read_canonical_shared(sib4).unwrap();
    // Read 8 of every 20 files across 18 groups (mirroring small_runs.rs) so short runs
    // fill > 1 MiB of probation with unread siblings (offset % 20 in 8..11).
    for i in (20..files.len()).filter(|n| n % 20 < 8) {
        let _ = base
            .plan_read(files[i].0, 0, 128)
            .unwrap()
            .shared()
            .unwrap();
    }
    let (push_id, push_bytes) = make_body(777, 256 * 1024, false);
    store.objects.lock().unwrap().insert(push_id, push_bytes);
    let _ = client.read_canonical(push_id).unwrap();
    let after_evict = cache.diagnostics().unwrap();
    assert!(
        after_evict.speculative_unused_evictions > 0,
        "expected unused probation evictions: {after_evict:?}"
    );
    assert_eq!(body4.as_slice(), body4_copy.as_slice());
    assert!(kept_slice.unwrap().as_slice().len() == 128);

    // Competing normal vs speculative fill on the same object keeps a single charge
    // and normal residency without downgrade.
    let target = files[15];
    let prime = [files[12].0, files[13].0, files[14].0];
    let c2_store = store.clone();
    let barrier = Arc::new(Barrier::new(2));
    let b_hook = Arc::clone(&barrier);
    let c_norm = Arc::clone(&client);
    let target_id = target.1;
    let hook_t = Arc::clone(&hook);
    let base_race = BaseView::open(Arc::clone(&client), root, scope).unwrap();
    let t = std::thread::spawn(move || {
        for s in prime {
            base_race
                .plan_read(s, 0, 128)
                .unwrap()
                .emit(&mut Vec::new())
                .unwrap();
        }
        *hook_t.lock().unwrap() = Some(Box::new(move || {
            // Race normal demand fill while sibling fetch is outside the cache lock.
            assert_eq!(
                c_norm.read_canonical_shared(target_id).unwrap().len(),
                c2_store.objects.lock().unwrap()[&target_id].len()
            );
            b_hook.wait();
        }));
        base_race
            .plan_read(target.0, 0, 128)
            .unwrap()
            .emit(&mut Vec::new())
            .unwrap();
    });
    barrier.wait();
    t.join().unwrap();
    let before = cache.diagnostics().unwrap();
    let hits_before = before.cache_hits;
    let _ = client.read_canonical_shared(target_id).unwrap();
    assert_eq!(cache.diagnostics().unwrap().cache_hits, hits_before + 1);
}
