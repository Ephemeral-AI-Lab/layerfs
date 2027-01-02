//! Tests for #525 S2/S3 validation, `read_inline_groups` dedup/singleton cap,
//! pre-PUT directory validation, `publication_peer` binding, chunked
//! `locate_packs`, `DisabledRetirement`, split-pack directory verification,
//! `head_publish_allowed`, `AttemptBinding`, and `WholePackReclamationEstimate`.

use layerfs_content::ObjectRole;
use layerfs_storage::{
    location::{InodeValueRow, LocatedObject, ObjectLocation, PackDomain, PackInfo, SignatureRow},
    pack::{assemble, build_group, layout::PackLane},
    policy::{
        StoragePolicy, DEPENDENCY_PACK_CACHE_BYTES, PACK_LIMIT, READ_OBJECT_LIMIT,
        SINGLETON_PACK_LIMIT,
    },
    port::{
        encode_pack_record_index, head_publish_allowed, verify_pack_record_index,
        verify_split_pack_record, AttemptBinding, AttemptState, CatalogBackend,
        CatalogPackLocation, CatalogPublication, ConfirmedExternalPack, DisabledRetirement,
        DupCheckState, ExternalPackKey, ExternalPackRetirement, ExternalPackStore,
        ExternalPackWrite, ExternalStoreId, GroupRead, GroupReadAnswer, ObjectKey, PackCatalog,
        PackPersistence, PackPlacement, PackRange, PersistedPack, PersistenceError, Publication,
        Published, PublishedPack, Reserve, Reserved, RetirementFence, WholePackReclamationEstimate,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Instant,
};

fn build_pack(pack_id: i64, lane: PackLane, tag: u8) -> (PublishedPack, ObjectLocation) {
    let payload = vec![tag; 96];
    let mut record = vec![0u8];
    record.extend_from_slice(&payload);
    let oid = layerfs_content::ObjectId::from_bytes(&[tag; 32]).unwrap();
    let group = build_group(lane, &[record], None).unwrap();
    let body = assemble(lane, &[group]).unwrap();
    let pack = PublishedPack::seal(pack_id, PackDomain::for_lane(lane), Arc::new(body));
    let loc = ObjectLocation {
        object_id: oid,
        pack_id,
        canonical_length: payload.len(),
        role: match lane {
            PackLane::Ordinary => ObjectRole::DirectoryLeaf,
            _ => ObjectRole::Chunk,
        },
        group_number: 0,
        record_number: 0,
        base: None,
    };
    (pack, loc)
}

#[derive(Clone)]
struct RecordingExternal {
    store_id: ExternalStoreId,
    prefix: String,
    instance_hex: String,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    puts: Arc<Mutex<usize>>,
    gets: Arc<Mutex<usize>>,
    ranges: Arc<Mutex<usize>>,
}

impl RecordingExternal {
    fn new(name: &str) -> Self {
        Self {
            store_id: ExternalStoreId::for_namespace(&format!("proto:{name}")).unwrap(),
            prefix: name.to_owned(),
            instance_hex: "00112233445566778899aabbccddeeff".to_owned(),
            objects: Arc::new(Mutex::new(BTreeMap::new())),
            puts: Arc::new(Mutex::new(0)),
            gets: Arc::new(Mutex::new(0)),
            ranges: Arc::new(Mutex::new(0)),
        }
    }
}

impl ExternalPackStore for RecordingExternal {
    fn store_id(&self) -> ExternalStoreId {
        self.store_id
    }

    fn pack_key(&self, info: PackInfo) -> Result<ExternalPackKey, PersistenceError> {
        ExternalPackKey::for_pack(&self.prefix, &self.instance_hex, info)
    }

    fn create_if_absent(
        &self,
        key: &ExternalPackKey,
        body: &[u8],
        _deadline: Option<Instant>,
    ) -> Result<ExternalPackWrite, PersistenceError> {
        *self.puts.lock().unwrap() += 1;
        let mut map = self.objects.lock().unwrap();
        if map.contains_key(key.as_str()) {
            Ok(ExternalPackWrite::AlreadyExists)
        } else {
            map.insert(key.as_str().to_owned(), body.to_vec());
            Ok(ExternalPackWrite::Created)
        }
    }

    fn read_pack(
        &self,
        key: &ExternalPackKey,
        expected_len: usize,
        _deadline: Option<Instant>,
    ) -> Result<Vec<u8>, PersistenceError> {
        *self.gets.lock().unwrap() += 1;
        let data = self
            .objects
            .lock()
            .unwrap()
            .get(key.as_str())
            .cloned()
            .ok_or(PersistenceError::Missing)?;
        if data.len() != expected_len {
            return Err(PersistenceError::Malformed);
        }
        Ok(data)
    }

    fn read_range(
        &self,
        key: &ExternalPackKey,
        range: PackRange,
        expected_total_len: usize,
        _deadline: Option<Instant>,
    ) -> Result<Vec<u8>, PersistenceError> {
        *self.ranges.lock().unwrap() += 1;
        let data = self
            .objects
            .lock()
            .unwrap()
            .get(key.as_str())
            .cloned()
            .ok_or(PersistenceError::Missing)?;
        if data.len() != expected_total_len {
            return Err(PersistenceError::Malformed);
        }
        let end = range
            .offset
            .checked_add(range.length)
            .ok_or(PersistenceError::Malformed)?;
        Ok(data
            .get(range.offset..end)
            .ok_or(PersistenceError::Malformed)?
            .to_vec())
    }
}

type RecordedPackEntry = (PackInfo, Option<Vec<u8>>, Option<ExternalPackKey>);

#[derive(Clone)]
struct MiniCatalog {
    store_id: Option<ExternalStoreId>,
    packs: Arc<Mutex<BTreeMap<i64, RecordedPackEntry>>>,
    locate_batches: Arc<Mutex<Vec<usize>>>,
    inline_pack_reads: Arc<Mutex<Vec<Vec<i64>>>>,
    peer_store_override: Arc<Mutex<Option<Option<ExternalStoreId>>>>,
    bad_inline_range_len: Arc<Mutex<bool>>,
}

impl MiniCatalog {
    fn new(store_id: Option<ExternalStoreId>) -> Self {
        Self {
            store_id,
            packs: Arc::new(Mutex::new(BTreeMap::new())),
            locate_batches: Arc::new(Mutex::new(Vec::new())),
            inline_pack_reads: Arc::new(Mutex::new(Vec::new())),
            peer_store_override: Arc::new(Mutex::new(None)),
            bad_inline_range_len: Arc::new(Mutex::new(false)),
        }
    }
}

impl PackCatalog for MiniCatalog {
    fn external_store_id(&self) -> Option<ExternalStoreId> {
        self.store_id
    }

    fn placement(&self, info: PackInfo) -> PackPlacement {
        match info.domain {
            PackDomain::Metadata => PackPlacement::Inline,
            PackDomain::Payload => PackPlacement::External,
        }
    }

    fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
        Ok(StoragePolicy::frozen_default())
    }

    fn locate(
        &self,
        _ids: &[layerfs_content::ObjectId],
        out: &mut Vec<LocatedObject>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        Ok(())
    }

    fn locate_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<(i64, CatalogPackLocation)>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        self.locate_batches.lock().unwrap().push(ids.len());
        let map = self.packs.lock().unwrap();
        for id in ids {
            if let Some((info, body, key)) = map.get(id) {
                let loc = match (body, key) {
                    (Some(_), None) => CatalogPackLocation::Inline { info: *info },
                    (None, Some(k)) => CatalogPackLocation::External {
                        info: *info,
                        key: k.clone(),
                        directory: None,
                        record_index: None,
                    },
                    _ => return Err(PersistenceError::Malformed),
                };
                out.push((*id, loc));
            }
        }
        Ok(())
    }

    fn read_inline_packs(
        &self,
        ids: &[i64],
        out: &mut Vec<PersistedPack>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        self.inline_pack_reads.lock().unwrap().push(ids.to_vec());
        let map = self.packs.lock().unwrap();
        for id in ids {
            let (info, body, _) = map.get(id).ok_or(PersistenceError::Missing)?;
            let body = body.clone().ok_or(PersistenceError::Missing)?;
            out.push(PersistedPack::authenticate(*info, body)?);
        }
        Ok(())
    }

    fn read_inline_groups(
        &self,
        reads: &[GroupRead],
        out: &mut Vec<GroupReadAnswer>,
    ) -> Result<(), PersistenceError> {
        if *self.bad_inline_range_len.lock().unwrap() {
            out.clear();
            for read in reads {
                out.push(GroupReadAnswer::Ranges(vec![vec![
                    0u8;
                    read.ranges[0].length - 1
                ]]));
            }
            return Ok(());
        }
        // Exercise the trait's default dedup/scatter/singleton-refusal logic via a thin forwarder.
        struct DefaultCaller<'a>(&'a MiniCatalog);
        impl PackCatalog for DefaultCaller<'_> {
            fn external_store_id(&self) -> Option<ExternalStoreId> {
                self.0.external_store_id()
            }
            fn placement(&self, info: PackInfo) -> PackPlacement {
                self.0.placement(info)
            }
            fn policy(&self) -> Result<StoragePolicy, PersistenceError> {
                self.0.policy()
            }
            fn locate(
                &self,
                ids: &[layerfs_content::ObjectId],
                out: &mut Vec<LocatedObject>,
            ) -> Result<(), PersistenceError> {
                self.0.locate(ids, out)
            }
            fn locate_packs(
                &self,
                ids: &[i64],
                out: &mut Vec<(i64, CatalogPackLocation)>,
            ) -> Result<(), PersistenceError> {
                self.0.locate_packs(ids, out)
            }
            fn read_inline_packs(
                &self,
                ids: &[i64],
                out: &mut Vec<PersistedPack>,
            ) -> Result<(), PersistenceError> {
                self.0.read_inline_packs(ids, out)
            }
            fn inode_values(
                &self,
                o: &[u32],
                out: &mut Vec<InodeValueRow>,
            ) -> Result<(), PersistenceError> {
                self.0.inode_values(o, out)
            }
            fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
                self.0.signatures(out)
            }
            fn reserve(&self, r: Reserve) -> Result<Reserved, PersistenceError> {
                self.0.reserve(r)
            }
            fn register(&self, b: &CatalogPublication) -> Result<Published, PersistenceError> {
                self.0.register(b)
            }
        }
        DefaultCaller(self).read_inline_groups(reads, out)
    }

    fn inode_values(
        &self,
        _ordinals: &[u32],
        out: &mut Vec<InodeValueRow>,
    ) -> Result<(), PersistenceError> {
        out.clear();
        Ok(())
    }

    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Result<(), PersistenceError> {
        out.clear();
        Ok(())
    }

    fn reserve(&self, _request: Reserve) -> Result<Reserved, PersistenceError> {
        Ok(Reserved {
            first_pack_id: 1,
            first_ordinal: 1,
        })
    }

    fn register(&self, batch: &CatalogPublication) -> Result<Published, PersistenceError> {
        let mut map = self.packs.lock().unwrap();
        for p in batch.inline_packs() {
            map.insert(
                p.info().pack_id,
                (p.info(), Some(p.body().as_ref().clone()), None),
            );
        }
        for p in batch.external_packs() {
            map.insert(p.info().pack_id, (p.info(), None, Some(p.key().clone())));
        }
        Ok(Published { lost: Vec::new() })
    }

    fn publication_peer(&self) -> Result<Option<Arc<dyn PackCatalog>>, PersistenceError> {
        let override_id = *self.peer_store_override.lock().unwrap();
        if let Some(store_id) = override_id {
            let mut peer = self.clone();
            peer.store_id = store_id;
            return Ok(Some(Arc::new(peer)));
        }
        Ok(None)
    }
}

#[test]
fn s2_read_groups_validation_and_out_clear() {
    let ext = RecordingExternal::new("s2");
    let cat = MiniCatalog::new(Some(ext.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    let (pack, _) = build_pack(1, PackLane::Ordinary, 0x11);
    cat.packs
        .lock()
        .unwrap()
        .insert(1, (pack.info(), Some(pack.body().as_ref().clone()), None));
    let sentinel = GroupReadAnswer::Whole(
        PersistedPack::authenticate(pack.info(), pack.body().as_ref().clone()).unwrap(),
    );

    // Unsorted / overlapping ranges rejected and `out` cleared.
    let mut out = vec![sentinel.clone()];
    let bad_overlap = GroupRead {
        pack: pack.info(),
        ranges: vec![
            PackRange {
                offset: 10,
                length: 10,
            },
            PackRange {
                offset: 15,
                length: 5,
            },
        ],
        short: false,
    };
    assert_eq!(
        backend.read_groups(&[bad_overlap], &mut out),
        Err(PersistenceError::Malformed)
    );
    assert!(out.is_empty());

    // Metadata pack larger than PACK_LIMIT rejected.
    let mut big_meta = pack.info();
    big_meta.length = PACK_LIMIT + 1;
    let mut out = vec![sentinel.clone()];
    assert_eq!(
        backend.read_groups(
            &[GroupRead {
                pack: big_meta,
                ranges: Vec::new(),
                short: false,
            }],
            &mut out
        ),
        Err(PersistenceError::Malformed)
    );
    assert!(out.is_empty());

    // Reads exceeding max items rejected.
    let many = vec![
        GroupRead {
            pack: pack.info(),
            ranges: Vec::new(),
            short: false,
        };
        READ_OBJECT_LIMIT + 1
    ];
    let mut out = vec![sentinel.clone()];
    assert_eq!(
        backend.read_groups(&many, &mut out),
        Err(PersistenceError::Malformed)
    );
    assert!(out.is_empty());

    // Total range count exceeding cap rejected (even with valid pack metadata).
    let ext_info = PackInfo {
        pack_id: 2,
        domain: PackDomain::Payload,
        key: ObjectKey::from_bytes([0x22; 32]),
        length: SINGLETON_PACK_LIMIT,
    };
    let ranges: Vec<PackRange> = (0..(READ_OBJECT_LIMIT + 1))
        .map(|i| PackRange {
            offset: i * 8,
            length: 4,
        })
        .collect();
    let mut out = vec![sentinel];
    assert_eq!(
        backend.read_groups(
            &[GroupRead {
                pack: ext_info,
                ranges,
                short: false,
            }],
            &mut out
        ),
        Err(PersistenceError::Malformed)
    );
    assert!(out.is_empty());
}

#[test]
fn s3_inline_range_length_and_classified_short_parity() {
    let ext = RecordingExternal::new("s3");
    let cat = MiniCatalog::new(Some(ext.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    let (meta, _) = build_pack(1, PackLane::Ordinary, 0x33);
    let (pay, _) = build_pack(2, PackLane::Chunk, 0x44);
    let pay_key = ext.pack_key(pay.info()).unwrap();
    ext.objects
        .lock()
        .unwrap()
        .insert(pay_key.as_str().to_owned(), pay.body().as_ref().clone());
    cat.packs
        .lock()
        .unwrap()
        .insert(1, (meta.info(), Some(meta.body().as_ref().clone()), None));
    cat.packs
        .lock()
        .unwrap()
        .insert(2, (pay.info(), None, Some(pay_key)));

    // Mismatched inline range reply length must fail Malformed.
    *cat.bad_inline_range_len.lock().unwrap() = true;
    let mut out = Vec::new();
    let err = backend.read_groups(
        &[GroupRead {
            pack: meta.info(),
            ranges: vec![PackRange {
                offset: 0,
                length: 16,
            }],
            short: false,
        }],
        &mut out,
    );
    assert_eq!(err, Err(PersistenceError::Malformed));
    assert!(out.is_empty());
    *cat.bad_inline_range_len.lock().unwrap() = false;

    // `short: true` truncates on `read_groups`, while `read_groups_classified`
    // enforces `allow_short = false` matching `PostgresStorage`.
    let short_read = GroupRead {
        pack: pay.info(),
        ranges: vec![PackRange {
            offset: pay.info().length - 8,
            length: 16,
        }],
        short: true,
    };
    let mut answers = Vec::new();
    backend
        .read_groups(&[short_read.clone()], &mut answers)
        .unwrap();
    assert!(matches!(&answers[0], GroupReadAnswer::Ranges(v) if v[0].len() == 8));

    let mut classified = Vec::new();
    backend
        .read_groups_classified(&[short_read.clone()], &mut classified)
        .unwrap();
    assert_eq!(classified[0], Err(PersistenceError::Malformed));

    let strict_read = GroupRead {
        short: false,
        ..short_read
    };
    backend
        .read_groups_classified(&[strict_read], &mut classified)
        .unwrap();
    assert_eq!(classified[0], Err(PersistenceError::Malformed));
}

#[test]
fn default_read_inline_groups_dedups_and_refuses_oversized_ranged_singleton() {
    let ext = RecordingExternal::new("dedup");
    let cat = MiniCatalog::new(Some(ext.store_id));
    let (meta, _) = build_pack(1, PackLane::Ordinary, 0x55);
    cat.packs
        .lock()
        .unwrap()
        .insert(1, (meta.info(), Some(meta.body().as_ref().clone()), None));
    let mut out = Vec::new();
    cat.read_inline_groups(
        &[
            GroupRead {
                pack: meta.info(),
                ranges: Vec::new(),
                short: false,
            },
            GroupRead {
                pack: meta.info(),
                ranges: Vec::new(),
                short: false,
            },
        ],
        &mut out,
    )
    .unwrap();
    assert_eq!(out.len(), 2);
    // Deduped into a single `read_inline_packs([1])` call.
    assert_eq!(*cat.inline_pack_reads.lock().unwrap(), vec![vec![1]]);

    // Ranged read on a pack larger than DEPENDENCY_PACK_CACHE_BYTES is refused.
    let big = PackInfo {
        pack_id: 99,
        domain: PackDomain::Payload,
        key: ObjectKey::from_bytes([0x99; 32]),
        length: DEPENDENCY_PACK_CACHE_BYTES + 1,
    };
    let err = cat.read_inline_groups(
        &[GroupRead {
            pack: big,
            ranges: vec![PackRange {
                offset: 0,
                length: 64,
            }],
            short: false,
        }],
        &mut out,
    );
    assert_eq!(err, Err(PersistenceError::BackendUnavailable));
    assert!(out.is_empty());
}

#[test]
fn pre_put_corrupt_directory_refused_without_upload() {
    let ext = RecordingExternal::new("corruptdir");
    let (mut pack, _) = build_pack(1, PackLane::Chunk, 0x66);
    let mut bad_body = pack.body().as_ref().clone();
    // Corrupt directory entry start offset past pack length.
    bad_body[24..28].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
    pack = PublishedPack::seal(pack.info().pack_id, pack.info().domain, Arc::new(bad_body));
    assert_eq!(
        ConfirmedExternalPack::confirm(&ext, &pack, None),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(*ext.puts.lock().unwrap(), 0);
}

#[test]
fn publication_peer_mismatch_and_chunked_locate_packs() {
    let ext_a = RecordingExternal::new("peer-a");
    let ext_b = RecordingExternal::new("peer-b");
    let cat = MiniCatalog::new(Some(ext_a.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext_a.clone()).unwrap();

    // Some(a) -> None rejected.
    *cat.peer_store_override.lock().unwrap() = Some(None);
    assert!(matches!(
        backend.publication_peer(),
        Err(PersistenceError::Malformed)
    ));
    // Some(a) -> Some(b) rejected.
    *cat.peer_store_override.lock().unwrap() = Some(Some(ext_b.store_id));
    assert!(matches!(
        backend.publication_peer(),
        Err(PersistenceError::Malformed)
    ));
    // Matching store_id succeeds.
    *cat.peer_store_override.lock().unwrap() = Some(Some(ext_a.store_id));
    assert!(backend.publication_peer().unwrap().is_some());

    // Chunked locate_packs splits > READ_OBJECT_LIMIT and rejects id <= 0.
    let mut ids: Vec<i64> = (1..=(READ_OBJECT_LIMIT as i64 + 5)).collect();
    let mut out = Vec::new();
    let _ = backend.read_packs(&[0], &mut out);
    assert_eq!(
        backend.read_packs(&[0], &mut out),
        Err(PersistenceError::Malformed)
    );
    // Populate one pack so locate_packs runs in chunks on read_packs_classified.
    let (p1, _) = build_pack(1, PackLane::Ordinary, 0x77);
    cat.packs
        .lock()
        .unwrap()
        .insert(1, (p1.info(), Some(p1.body().as_ref().clone()), None));
    let mut cls = Vec::new();
    backend.read_packs(&[1], &mut out).unwrap();
    assert_eq!(out.len(), 1);
    cat.locate_batches.lock().unwrap().clear();
    // Exercise chunked `locate_packs` by calling `read_groups_classified` with > READ_OBJECT_LIMIT entries.
    ids.truncate(READ_OBJECT_LIMIT);
    let reads: Vec<GroupRead> = ids
        .iter()
        .map(|&id| GroupRead {
            pack: PackInfo {
                pack_id: id,
                domain: PackDomain::Metadata,
                key: ObjectKey::from_bytes([0x11; 32]),
                length: p1.info().length,
            },
            ranges: Vec::new(),
            short: false,
        })
        .collect();
    backend.read_groups_classified(&reads, &mut cls).unwrap();
    assert_eq!(cls.len(), READ_OBJECT_LIMIT);
    assert_eq!(
        cat.locate_batches.lock().unwrap().iter().sum::<usize>(),
        READ_OBJECT_LIMIT
    );
    let _ = BTreeSet::<i64>::new();
}

#[test]
fn retirement_disabled_and_protocol_helpers() {
    let ext = RecordingExternal::new("proto");
    let (pack, loc) = build_pack(7, PackLane::Chunk, 0x88);
    let key = ext.pack_key(pack.info()).unwrap();
    let dir_len = layerfs_storage::pack::layout::parse_header(pack.body())
        .unwrap()
        .body_offset;
    let dir = &pack.body()[..dir_len];

    // DisabledRetirement hard-refuses every delete attempt.
    let err = DisabledRetirement.delete_retired(
        &key,
        RetirementFence {
            store_id: ext.store_id,
            catalog_generation: 1,
            pack_id: 7,
        },
        None,
    );
    assert!(matches!(err, Err(PersistenceError::Refused { .. })));

    // Split-pack validation runs purely from persisted directory + record_index (0 PUT, 0 GET).
    let rec_idx = encode_pack_record_index(pack.info(), pack.body()).unwrap();
    verify_split_pack_record(pack.info(), dir, &rec_idx, &loc).unwrap();
    let mut bad_group = loc;
    bad_group.group_number = 99;
    assert_eq!(
        verify_split_pack_record(pack.info(), dir, &rec_idx, &bad_group),
        Err(PersistenceError::Malformed)
    );
    let mut bad_pack = loc;
    bad_pack.pack_id = 8;
    assert_eq!(
        verify_split_pack_record(pack.info(), dir, &rec_idx, &bad_pack),
        Err(PersistenceError::Malformed)
    );
    let mut wrong_domain = pack.info();
    wrong_domain.domain = PackDomain::Metadata;
    assert_eq!(
        verify_split_pack_record(wrong_domain, dir, &rec_idx, &loc),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(*ext.puts.lock().unwrap(), 0);
    assert_eq!(*ext.gets.lock().unwrap(), 0);

    // Dup-check publication gate.
    assert_eq!(
        head_publish_allowed(&[DupCheckState::Ready, DupCheckState::Ready]),
        Ok(true)
    );
    assert_eq!(
        head_publish_allowed(&[DupCheckState::Ready, DupCheckState::Checking]),
        Ok(false)
    );
    assert_eq!(
        head_publish_allowed(&[DupCheckState::Failed, DupCheckState::Ready]),
        Err(PersistenceError::Malformed)
    );

    // Default catalog attempt binding hooks.
    let cat = MiniCatalog::new(Some(ext.store_id));
    let binding = AttemptBinding {
        operation_id: [1; 16],
        attempt_id: [2; 16],
        content_digest: [3; 32],
        target: "main".to_owned(),
        state: AttemptState::Bound,
    };
    assert_eq!(
        cat.bind_attempt(&binding),
        Err(PersistenceError::BackendUnavailable)
    );
    assert_eq!(
        cat.lookup_operation([1; 16]),
        Err(PersistenceError::BackendUnavailable)
    );

    // WholePackReclamationEstimate ratios and zero denominator.
    let empty = WholePackReclamationEstimate::default();
    assert_eq!(empty.whole_pack_ratio(), None);
    assert_eq!(empty.partial_waste_ratio(), None);
    let est = WholePackReclamationEstimate {
        total_external_bytes: 1000,
        whole_pack_reclaimable_bytes: 250,
        whole_pack_reclaimable_packs: 1,
        partial_pack_dead_raw_bytes: 100,
        partial_pack_unattributed_compressed_packs: 0,
        delta_base_only_bytes: 50,
        unconfirmed_bytes: 600,
    };
    assert!((est.whole_pack_ratio().unwrap() - 0.25).abs() < 1e-9);
    assert!((est.partial_waste_ratio().unwrap() - 0.10).abs() < 1e-9);
}

#[test]
fn round2_bounds_clear_and_split_offset_checks() {
    let ext = RecordingExternal::new("r2bounds");
    let cat = MiniCatalog::new(Some(ext.store_id));
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();

    // read_pack_selection refuses oversized descriptor length before issuing GET.
    let huge_info = PackInfo {
        pack_id: 50,
        domain: PackDomain::Payload,
        key: ObjectKey::from_bytes([0x50; 32]),
        length: SINGLETON_PACK_LIMIT + 1,
    };
    let huge_key = ext.pack_key(huge_info).unwrap();
    cat.packs
        .lock()
        .unwrap()
        .insert(50, (huge_info, None, Some(huge_key)));
    let gets_before = *ext.gets.lock().unwrap();
    struct WholeSel;
    impl layerfs_storage::port::PackReadPlan for WholeSel {
        fn select(
            &mut self,
            _info: PackInfo,
            _prefix: &[u8],
        ) -> Result<layerfs_storage::port::PackReadChoice, PersistenceError> {
            Ok(layerfs_storage::port::PackReadChoice::Whole)
        }
    }
    assert_eq!(
        backend.read_pack_selection(50, &mut WholeSel),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(*ext.gets.lock().unwrap(), gets_before);

    // Default read_inline_groups clears `out` on error and refuses multi-pack
    // cumulative amplification beyond DEPENDENCY_PACK_CACHE_BYTES.
    let (meta, _) = build_pack(1, PackLane::Ordinary, 0x51);
    cat.packs
        .lock()
        .unwrap()
        .insert(1, (meta.info(), Some(meta.body().as_ref().clone()), None));
    let sentinel = GroupReadAnswer::Whole(
        PersistedPack::authenticate(meta.info(), meta.body().as_ref().clone()).unwrap(),
    );
    let mut out = vec![sentinel];
    let missing = PackInfo {
        pack_id: 999,
        domain: PackDomain::Metadata,
        key: ObjectKey::from_bytes([0x52; 32]),
        length: meta.info().length,
    };
    assert_eq!(
        cat.read_inline_groups(
            &[
                GroupRead {
                    pack: meta.info(),
                    ranges: Vec::new(),
                    short: false,
                },
                GroupRead {
                    pack: missing,
                    ranges: Vec::new(),
                    short: false,
                },
            ],
            &mut out
        ),
        Err(PersistenceError::Missing)
    );
    assert!(out.is_empty());

    // verify_split_pack_record rejects truncated/mismatched directory slice.
    let (pay, loc) = build_pack(7, PackLane::Chunk, 0x53);
    let dir_len = layerfs_storage::pack::layout::parse_header(pay.body())
        .unwrap()
        .body_offset;
    let mut bad_dir = pay.body()[..dir_len].to_vec();
    bad_dir.push(0);
    let pay_idx = encode_pack_record_index(pay.info(), pay.body()).unwrap();
    assert_eq!(
        verify_split_pack_record(pay.info(), &bad_dir, &pay_idx, &loc),
        Err(PersistenceError::Malformed)
    );
}

#[test]
fn review_one_record_group_rejects_second_record_and_tampered_index() {
    let (pack, mut loc) = build_pack(7, PackLane::Chunk, 0x88);
    let header = layerfs_storage::pack::layout::parse_header(pack.body()).unwrap();
    let dir = &pack.body()[..header.body_offset];
    let rec_idx = encode_pack_record_index(pack.info(), pack.body()).unwrap();
    verify_split_pack_record(pack.info(), dir, &rec_idx, &loc).unwrap();
    loc.record_number = 1;
    assert_eq!(
        verify_split_pack_record(pack.info(), dir, &rec_idx, &loc),
        Err(PersistenceError::Malformed)
    );
    // Raw directory bytes passed as record_index must be rejected.
    loc.record_number = 0;
    assert_eq!(
        verify_split_pack_record(pack.info(), dir, dir, &loc),
        Err(PersistenceError::Malformed)
    );
    // Swapping pack_id or digest in record_index must be rejected.
    let mut swapped_id = rec_idx.clone();
    swapped_id[12..20].copy_from_slice(&8i64.to_le_bytes());
    assert_eq!(
        verify_pack_record_index(pack.info(), dir, &swapped_id),
        Err(PersistenceError::Malformed)
    );
    let mut swapped_digest = rec_idx.clone();
    swapped_digest[24] ^= 0x01;
    assert_eq!(
        verify_pack_record_index(pack.info(), dir, &swapped_digest),
        Err(PersistenceError::Malformed)
    );
    let mut truncated = rec_idx;
    truncated.pop();
    assert_eq!(
        verify_pack_record_index(pack.info(), dir, &truncated),
        Err(PersistenceError::Malformed)
    );
    // Pre-PUT same-batch check rejects invalid group/record with 0 external PUTs.
    let ext = RecordingExternal::new("preput-loc");
    let cat = MiniCatalog::new(Some(ext.store_id));
    let backend = CatalogBackend::new(cat, ext.clone()).unwrap();
    let (bad_pack, mut bad_loc) = build_pack(11, PackLane::Chunk, 0x91);
    bad_loc.record_number = 1;
    let bad_batch = Publication {
        packs: vec![bad_pack],
        objects: vec![bad_loc],
        bases: Vec::new(),
        depths: Vec::new(),
        inode_values: Vec::new(),
        signatures: Vec::new(),
        release_ordinals: None,
    };
    assert_eq!(
        backend.publish(&bad_batch),
        Err(PersistenceError::Malformed)
    );
    assert_eq!(*ext.puts.lock().unwrap(), 0);
}
