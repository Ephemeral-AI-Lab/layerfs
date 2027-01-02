//! Tests for SQLite external-endpoint refusal, live PostgreSQL 17 Hybrid
//! schema 9 (`PostgresHybridCatalog` + `CatalogBackend`), upgrade refusal,
//! and live `PostgresExtDriver::connect_live`.

use super::support::pg::{catalog, url, Schema};
use layerfs_content::ObjectRole;
use layerfs_persistence::{
    plugin::{
        DataPlugin, DeltaOp, DeltaRecord, DerivedIndexPlugin, PluginQuery, PostgresExtDriver,
    },
    upgrade::{upgrade_postgresql, UpgradeError, UpgradeRequest},
    HybridPostgresConfig, PersistenceConfig, PostgresHandles, PostgresHybridCatalog,
    PostgresSelection, SqliteHandles,
};
use layerfs_storage::{
    location::{ObjectLocation, PackDomain, PackInfo},
    pack::{assemble, build_group, layout::PackLane},
    port::{
        verify_split_pack_record, AttemptBinding, AttemptState, CatalogBackend, ExternalPackKey,
        ExternalPackRetirement, ExternalPackStore, ExternalPackWrite, ExternalStoreId,
        OperationLookup, PackCatalog, PackPersistence, PackRange, PersistenceError, Publication,
        PublishedPack, Reserve, RetirementFence,
    },
    StoragePolicy,
};
use std::{
    collections::BTreeMap,
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::Instant,
};

const CURSOR: [u8; 32] = [29; 32];

struct SchemaGuard {
    url: String,
    schemas: Vec<String>,
}

impl Drop for SchemaGuard {
    fn drop(&mut self) {
        if let Ok(mut client) = postgres::Client::connect(&self.url, postgres::NoTls) {
            for s in &self.schemas {
                let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {s} CASCADE;"));
            }
        }
    }
}

#[derive(Clone)]
struct CheckingExternal {
    store_id: ExternalStoreId,
    prefix: String,
    instance_hex: String,
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    observer: Arc<Mutex<Option<postgres::Client>>>,
    puts: Arc<Mutex<usize>>,
    gets: Arc<Mutex<usize>>,
    saw_tx_during_io: Arc<Mutex<bool>>,
}

impl CheckingExternal {
    fn new(prefix: &str, instance_hex: &str, namespace: &str) -> Self {
        let store_id =
            ExternalStoreId::for_namespace(&format!("hybrid-pg-v9\0{namespace}\0{instance_hex}\0"))
                .unwrap();
        Self {
            store_id,
            prefix: prefix.to_owned(),
            instance_hex: instance_hex.to_owned(),
            objects: Arc::new(Mutex::new(BTreeMap::new())),
            observer: Arc::new(Mutex::new(None)),
            puts: Arc::new(Mutex::new(0)),
            gets: Arc::new(Mutex::new(0)),
            saw_tx_during_io: Arc::new(Mutex::new(false)),
        }
    }

    fn bind_store_id(mut self, cat: &PostgresHybridCatalog, pg_url: &str) -> Self {
        self.store_id = cat.external_store_id().unwrap();
        let obs = postgres::Client::connect(pg_url, postgres::NoTls).unwrap();
        *self.observer.lock().unwrap() = Some(obs);
        self
    }

    fn check_no_pg_tx(&self) {
        if let Some(obs) = self.observer.lock().unwrap().as_mut() {
            let count: i64 = obs
                .query_one(
                    "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() \
                     AND pid <> pg_backend_pid() \
                     AND state LIKE 'idle in transaction%'",
                    &[],
                )
                .unwrap()
                .get(0);
            if count > 0 {
                *self.saw_tx_during_io.lock().unwrap() = true;
            }
        }
    }
}

impl ExternalPackStore for CheckingExternal {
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
        self.check_no_pg_tx();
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
        self.check_no_pg_tx();
        *self.gets.lock().unwrap() += 1;
        let bytes = self
            .objects
            .lock()
            .unwrap()
            .get(key.as_str())
            .cloned()
            .ok_or(PersistenceError::Missing)?;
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
        _deadline: Option<Instant>,
    ) -> Result<Vec<u8>, PersistenceError> {
        self.check_no_pg_tx();
        *self.gets.lock().unwrap() += 1;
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
        Ok(bytes
            .get(range.offset..end)
            .ok_or(PersistenceError::Malformed)?
            .to_vec())
    }
}

fn make_pub(pack_id: i64, lane: PackLane, tag: u8) -> (Publication, ObjectLocation) {
    let payload = vec![tag; 128];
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
    let pub_batch = Publication {
        packs: vec![pack],
        objects: vec![loc],
        bases: Vec::new(),
        depths: Vec::new(),
        inode_values: Vec::new(),
        signatures: Vec::new(),
        release_ordinals: None,
    };
    (pub_batch, loc)
}

#[test]
fn sqlite_rejects_external_endpoint() {
    let path = std::env::temp_dir().join(format!("lfs-sqlite-guard-{}", std::process::id()));
    assert!(PersistenceConfig::sqlite_with_external_check(&path, None).is_ok());
    assert!(PersistenceConfig::sqlite_with_external_check(&path, Some("")).is_ok());
    assert!(matches!(
        PersistenceConfig::sqlite_with_external_check(&path, Some("s3://bucket/prefix")),
        Err(PersistenceError::Refused { .. })
    ));
    assert!(matches!(
        SqliteHandles::reject_external_endpoint(Some("r2://bucket/prefix")),
        Err(PersistenceError::Refused { .. })
    ));
}

#[test]
fn hybrid_pg_schema_9_contract_and_live_pgext_driver() {
    let Some(pg_url) = url() else { return };
    let schema_name = format!("hybrid_v9_test_{}", std::process::id());
    let ext_schema = format!("layerfs_plugin_pgext_{}", std::process::id());
    let _guard = SchemaGuard {
        url: pg_url.clone(),
        schemas: vec![schema_name.clone(), ext_schema.clone()],
    };
    let inline_schema = Schema::new(pg_url.clone(), "hybrid_v8_cross");
    let ns = "s3://test-bucket/layerfs-hybrid";
    let binding = format!("hybrid-v9-binding-{}", std::process::id()).into_bytes();

    // Create an inline schema-8 Store first to test cross-mode refusal.
    let _inline = PostgresHandles::create(
        &inline_schema.selection(),
        StoragePolicy::frozen_default(),
        &catalog(&binding, CURSOR, 3),
    )
    .unwrap();
    let cfg_inline = HybridPostgresConfig::new(&pg_url, &inline_schema.name, ns, -1).unwrap();
    assert!(!format!("{cfg_inline:?}").contains(&pg_url));
    assert_eq!(cfg_inline.schema(), inline_schema.name);
    assert_eq!(cfg_inline.blob_namespace(), ns);
    assert!(matches!(
        PostgresHybridCatalog::open(&cfg_inline),
        Err(PersistenceError::Refused { .. })
    ));

    // Create and reopen Hybrid schema-9 catalog with binding verification.
    let cfg = HybridPostgresConfig::new(&pg_url, &schema_name, ns, 86_400).unwrap();
    let cat = Arc::new(
        PostgresHybridCatalog::create(
            &cfg,
            StoragePolicy::frozen_default(),
            &catalog(&binding, CURSOR, 3),
        )
        .unwrap(),
    );
    assert!(matches!(
        PostgresHybridCatalog::open_checked(&cfg, Some(b"wrong-binding")),
        Err(PersistenceError::Refused { .. })
    ));
    let _ = PostgresHybridCatalog::open_checked(&cfg, Some(&binding)).unwrap();

    // Inline PG open and upgrade_postgresql must both refuse schema 9 by name.
    let sel9 = PostgresSelection::new(pg_url.clone(), schema_name.clone());
    let inline_err = match PostgresHandles::open_writable(&sel9, &binding, CURSOR) {
        Ok(_) => panic!("inline PG open must refuse Hybrid schema 9"),
        Err(err) => err,
    };
    assert!(
        format!("{inline_err:?}").contains("schema 9")
            || format!("{inline_err:?}").contains("Hybrid"),
        "expected schema-9 named refusal, got {inline_err:?}"
    );
    let cancel = AtomicBool::new(false);
    let upg_err = upgrade_postgresql(
        &pg_url,
        &schema_name,
        &UpgradeRequest {
            cancel: &cancel,
            failpoint: None,
        },
        &mut |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(&upg_err, UpgradeError::Unsupported(msg) if msg.contains("Hybrid") && !msg.contains("newer than this build")),
        "expected Hybrid Unsupported refusal, got {upg_err:?}"
    );

    // Wrong blob_namespace must refuse.
    let bad_ns = HybridPostgresConfig::new(&pg_url, &schema_name, "s3://wrong/ns", 86_400).unwrap();
    assert!(matches!(
        PostgresHybridCatalog::open(&bad_ns),
        Err(PersistenceError::Refused { .. })
    ));

    // Compose CatalogBackend over PostgresHybridCatalog + CheckingExternal.
    let ext = CheckingExternal::new("layerfs-hybrid", cat.instance_hex(), ns)
        .bind_store_id(&cat, &pg_url);
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    assert_eq!(
        backend.reserve(Reserve {
            packs: usize::MAX,
            ordinals: 1,
        }),
        Err(PersistenceError::Malformed)
    );
    let alloc = backend
        .reserve(Reserve {
            packs: 8,
            ordinals: 8,
        })
        .unwrap();
    let (meta_pub, _) = make_pub(alloc.first_pack_id, PackLane::Ordinary, 0x31);
    let (pay_pub, pay_loc) = make_pub(alloc.first_pack_id + 1, PackLane::Chunk, 0x41);
    backend.publish(&meta_pub).unwrap();
    backend.publish(&pay_pub).unwrap();
    assert!(!*ext.saw_tx_during_io.lock().unwrap());

    // Read external pack back and confirm no PG transaction was open during GET.
    let mut packs_out = Vec::new();
    backend
        .read_packs(&[alloc.first_pack_id + 1], &mut packs_out)
        .unwrap();
    assert_eq!(packs_out.len(), 1);
    assert!(!*ext.saw_tx_during_io.lock().unwrap());

    // Reopen fresh and verify split-pack directory verification uses 0 PUT / 0 GET.
    let puts_before = *ext.puts.lock().unwrap();
    let gets_before = *ext.gets.lock().unwrap();
    let reopened = PostgresHybridCatalog::open(&cfg).unwrap();
    let mut locs = Vec::new();
    reopened
        .locate_packs(&[alloc.first_pack_id, alloc.first_pack_id + 1], &mut locs)
        .unwrap();
    assert_eq!(locs.len(), 2);
    assert!(matches!(
        locs[0].1,
        layerfs_storage::port::CatalogPackLocation::Inline { .. }
    ));
    match &locs[1].1 {
        layerfs_storage::port::CatalogPackLocation::External {
            info,
            directory: Some(dir),
            record_index: Some(rec_idx),
            ..
        } => {
            verify_split_pack_record(*info, dir, rec_idx, &pay_loc).unwrap();
        }
        other => panic!("expected External with directory, got {other:?}"),
    }
    assert_eq!(*ext.puts.lock().unwrap(), puts_before);
    assert_eq!(*ext.gets.lock().unwrap(), gets_before);

    // Durable attempt_binding lifecycle, regression refusal & conflicting digest refusal.
    let op = AttemptBinding {
        operation_id: [0x11; 16],
        attempt_id: [0x22; 16],
        content_digest: [0x33; 32],
        target: "main".to_owned(),
        state: AttemptState::Bound,
    };
    reopened.bind_attempt(&op).unwrap();
    assert_eq!(
        reopened.lookup_operation([0x11; 16]).unwrap(),
        OperationLookup::Found(op.clone())
    );
    let committed = AttemptBinding {
        state: AttemptState::Committed { commit_seq: 42 },
        ..op.clone()
    };
    reopened.bind_attempt(&committed).unwrap();
    assert_eq!(
        reopened.lookup_operation([0x11; 16]).unwrap(),
        OperationLookup::Found(committed)
    );
    assert_eq!(
        reopened.bind_attempt(&op),
        Err(PersistenceError::Malformed),
        "Committed -> Bound regression must be refused"
    );
    let conflict = AttemptBinding {
        content_digest: [0x44; 32],
        ..op
    };
    assert_eq!(
        reopened.bind_attempt(&conflict),
        Err(PersistenceError::Malformed)
    );

    // Unsorted inode_values request must be rejected cleanly.
    let mut iv_out = Vec::new();
    assert_eq!(
        reopened.inode_values(&[5, 2], &mut iv_out),
        Err(PersistenceError::Malformed)
    );
    assert!(iv_out.is_empty());

    // xid8-ordered catalog_outbox contiguous polling.
    let seq1 = reopened
        .append_outbox(1, b"main", [0xaa; 32], None, b"d1")
        .unwrap();
    let seq2 = reopened
        .append_outbox(1, b"main", [0xbb; 32], Some([0xaa; 32]), b"d2")
        .unwrap();
    assert!(seq2 > seq1);
    let entries = reopened.poll_outbox_contiguous(0, 16).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].commit_seq, seq1);
    assert_eq!(entries[1].commit_seq, seq2);

    // Retirement remains hard-disabled and reclamation estimate does 0 external ops.
    let ext_key = ext.pack_key(pay_pub.packs[0].info()).unwrap();
    assert!(matches!(
        reopened.retirement().delete_retired(
            &ext_key,
            RetirementFence {
                store_id: reopened.external_store_id().unwrap(),
                catalog_generation: reopened.fence().catalog_generation,
                pack_id: alloc.first_pack_id + 1,
            },
            None,
        ),
        Err(PersistenceError::Refused { .. })
    ));
    let est = reopened.estimate_reclamation().unwrap();
    assert_eq!(
        est.total_external_bytes,
        pay_pub.packs[0].info().length as u64
    );
    assert_eq!(est.whole_pack_reclaimable_bytes, 0);
    assert_eq!(*ext.puts.lock().unwrap(), puts_before);
    assert_eq!(*ext.gets.lock().unwrap(), gets_before);

    // Live PostgreSQL 17 PostgresExtDriver: dedup batch, text_query, and vector ranking.
    assert!(
        PostgresExtDriver::connect_live("pg-refuse", &pg_url, "public", Some(&schema_name))
            .is_err()
    );
    assert!(PostgresExtDriver::connect_live(
        "pg-refuse2",
        &pg_url,
        &schema_name,
        Some(&schema_name)
    )
    .is_err());
    let pgext =
        PostgresExtDriver::connect_live("pg-live", &pg_url, &ext_schema, Some(&schema_name))
            .unwrap();
    pgext
        .handshake(reopened.external_store_id().unwrap(), 1)
        .unwrap();
    let rec_old = DeltaRecord {
        object_id: [0x76; 32],
        branch_id: "main".to_owned(),
        path: "docs/readme.md".to_owned(),
        commit_seq: 1,
        op: DeltaOp::Upsert,
        text: Some("stale readme".to_owned()),
        vector: vec![0.0, 1.0],
        attributes: BTreeMap::new(),
    };
    let rec_new = DeltaRecord {
        object_id: [0x77; 32],
        branch_id: "main".to_owned(),
        path: "docs/readme.md".to_owned(),
        commit_seq: 2,
        op: DeltaOp::Upsert,
        text: Some("hello pgext".to_owned()),
        vector: vec![1.0, 0.0],
        attributes: BTreeMap::new(),
    };
    let rec_other = DeltaRecord {
        object_id: [0x78; 32],
        branch_id: "main".to_owned(),
        path: "docs/other.md".to_owned(),
        commit_seq: 2,
        op: DeltaOp::Upsert,
        text: Some("hello orthogonal".to_owned()),
        vector: vec![0.0, 1.0],
        attributes: BTreeMap::new(),
    };
    assert_eq!(
        pgext
            .apply_delta(&[rec_new, rec_old, rec_other], 2)
            .unwrap(),
        2
    );
    let miss_page = pgext
        .query(&PluginQuery {
            branch_id: Some("main".to_owned()),
            statement: None,
            text_query: Some("nomatch".to_owned()),
            vector_query: Vec::new(),
            cursor_token: None,
            limit: 8,
            min_commit_seq: 0,
        })
        .unwrap();
    assert!(miss_page.rows.is_empty());
    let vec_page = pgext
        .query(&PluginQuery {
            branch_id: Some("main".to_owned()),
            statement: None,
            text_query: Some("hello".to_owned()),
            vector_query: vec![1.0, 0.0],
            cursor_token: None,
            limit: 8,
            min_commit_seq: 0,
        })
        .unwrap();
    assert_eq!(vec_page.rows.len(), 2);
    assert_eq!(vec_page.rows[0].key, "docs/readme.md");
    assert!(vec_page.rows[0].score_micros > vec_page.rows[1].score_micros);
    assert!(
        pgext
            .health(2, std::time::Duration::from_secs(1))
            .unwrap()
            .ok
    );
}

#[test]
fn review_missing_record_in_second_batch_after_reopen() {
    let Some(pg_url) = url() else { return };
    let schema_name = format!("pr1847_case1_{}", std::process::id());
    let _guard = SchemaGuard {
        url: pg_url.clone(),
        schemas: vec![schema_name.clone()],
    };
    let ns = "s3://test-bucket/layerfs-hybrid";
    let binding = format!("pr1847-binding-1-{}", std::process::id()).into_bytes();
    let cfg = HybridPostgresConfig::new(&pg_url, &schema_name, ns, 86_400).unwrap();
    let cat = Arc::new(
        PostgresHybridCatalog::create(
            &cfg,
            StoragePolicy::frozen_default(),
            &catalog(&binding, CURSOR, 3),
        )
        .unwrap(),
    );
    let ext = CheckingExternal::new("layerfs-hybrid", cat.instance_hex(), ns)
        .bind_store_id(&cat, &pg_url);
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    let id = backend
        .reserve(Reserve {
            packs: 2,
            ordinals: 2,
        })
        .unwrap()
        .first_pack_id;
    let (first, x) = make_pub(id, PackLane::Chunk, 0x41);
    backend.publish(&first).unwrap();
    drop(backend);
    drop(cat);
    let fresh = Arc::new(PostgresHybridCatalog::open(&cfg).unwrap());
    let new_backend = CatalogBackend::new(fresh.clone(), ext.clone()).unwrap();
    let (mut second, _) = make_pub(id, PackLane::Chunk, 0x42);
    second.packs.clear();
    second.objects[0].record_number = 1;
    let y = second.objects[0].object_id;
    let puts = *ext.puts.lock().unwrap();
    let gets = *ext.gets.lock().unwrap();
    let result = new_backend.publish(&second);
    let mut rows = Vec::new();
    PostgresHybridCatalog::open(&cfg)
        .unwrap()
        .locate(&[x.object_id, y], &mut rows)
        .unwrap();
    assert!(result.is_err());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].location.object_id, x.object_id);
    assert_eq!(*ext.puts.lock().unwrap(), puts);
    assert_eq!(*ext.gets.lock().unwrap(), gets);

    // Cross-batch duplicate slot aliasing (different object_id Z claiming (id, 0, 0))
    // must be rejected by object_location_slot unique index without disturbing X.
    let (mut alias_batch, _) = make_pub(id, PackLane::Chunk, 0x49);
    alias_batch.packs.clear();
    let z = alias_batch.objects[0].object_id;
    assert!(new_backend.publish(&alias_batch).is_err());
    let mut alias_rows = Vec::new();
    PostgresHybridCatalog::open(&cfg)
        .unwrap()
        .locate(&[x.object_id, z], &mut alias_rows)
        .unwrap();
    assert_eq!(alias_rows.len(), 1);
    assert_eq!(alias_rows[0].location.object_id, x.object_id);
}

#[test]
fn review_prepared_under_previous_generation() {
    let Some(pg_url) = url() else { return };
    let schema_name = format!("pr1847_case2_{}", std::process::id());
    let _guard = SchemaGuard {
        url: pg_url.clone(),
        schemas: vec![schema_name.clone()],
    };
    let ns = "s3://test-bucket/layerfs-hybrid";
    let binding = format!("pr1847-binding-2-{}", std::process::id()).into_bytes();
    let cfg = HybridPostgresConfig::new(&pg_url, &schema_name, ns, 86_400).unwrap();
    let cat = Arc::new(
        PostgresHybridCatalog::create(
            &cfg,
            StoragePolicy::frozen_default(),
            &catalog(&binding, CURSOR, 3),
        )
        .unwrap(),
    );
    let ext = CheckingExternal::new("layerfs-hybrid", cat.instance_hex(), ns)
        .bind_store_id(&cat, &pg_url);
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    let id = backend
        .reserve(Reserve {
            packs: 3,
            ordinals: 2,
        })
        .unwrap()
        .first_pack_id;
    // Valid reuse across a fresh handle within the SAME generation must succeed.
    let (same_gen_pub, same_loc) = make_pub(id, PackLane::Chunk, 0x39);
    let same_gen_prepared = backend.prepare_publication(&same_gen_pub).unwrap();
    let same_gen_fresh = PostgresHybridCatalog::open(&cfg).unwrap();
    assert_eq!(
        cat.fence().catalog_generation,
        same_gen_fresh.fence().catalog_generation
    );
    same_gen_fresh.register(&same_gen_prepared).unwrap();

    // Prepare in generation 3, then bump DB catalog_incarnation to 4.
    let (first, _) = make_pub(id + 1, PackLane::Chunk, 0x41);
    let prepared = backend.prepare_publication(&first).unwrap();
    let mut db = postgres::Client::connect(&pg_url, postgres::NoTls).unwrap();
    let changed = db
        .execute(
            &format!(
                "UPDATE {schema_name}.history_meta \
                 SET catalog_incarnation = catalog_incarnation + 1 WHERE id=1"
            ),
            &[],
        )
        .unwrap();
    assert_eq!(changed, 1);
    let stale_result = cat.register(&prepared);
    assert!(stale_result.is_err());
    let fresh = PostgresHybridCatalog::open(&cfg).unwrap();
    assert_ne!(
        cat.fence().catalog_generation,
        fresh.fence().catalog_generation
    );
    let result = fresh.register(&prepared);
    assert!(result.is_err());
    // Also confirm a CatalogPublication built without catalog_generation is refused.
    let unfenced = layerfs_storage::port::CatalogPublication::new(
        Some(fresh.external_store_id().unwrap()),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        fresh.publication_bytes(),
    )
    .unwrap();
    assert!(fresh.register(&unfenced).is_err());
    let count: i64 = db
        .query_one(
            &format!("SELECT count(*) FROM {schema_name}.object_location"),
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(count, 1);
    let mut rows = Vec::new();
    fresh.locate(&[same_loc.object_id], &mut rows).unwrap();
    assert_eq!(rows.len(), 1);
}

#[test]
fn review_valid_second_batch_after_reopen_and_cross_pack_delta() {
    let Some(pg_url) = url() else { return };
    let schema_name = format!("pr1847_case3_{}", std::process::id());
    let _guard = SchemaGuard {
        url: pg_url.clone(),
        schemas: vec![schema_name.clone()],
    };
    let ns = "s3://test-bucket/layerfs-hybrid";
    let binding = format!("pr1847-binding-3-{}", std::process::id()).into_bytes();
    let cfg = HybridPostgresConfig::new(&pg_url, &schema_name, ns, 86_400).unwrap();
    let cat = Arc::new(
        PostgresHybridCatalog::create(
            &cfg,
            StoragePolicy::frozen_default(),
            &catalog(&binding, CURSOR, 3),
        )
        .unwrap(),
    );
    let ext = CheckingExternal::new("layerfs-hybrid", cat.instance_hex(), ns)
        .bind_store_id(&cat, &pg_url);
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    let id = backend
        .reserve(Reserve {
            packs: 3,
            ordinals: 2,
        })
        .unwrap()
        .first_pack_id;
    let (mut first, x) = make_pub(id, PackLane::Chunk, 0x41);
    let (mut second, y) = make_pub(id, PackLane::Chunk, 0x42);
    let mut rx = vec![0u8];
    rx.extend_from_slice(&[0x41; 128]);
    let mut ry = vec![0u8];
    ry.extend_from_slice(&[0x42; 128]);
    let group = build_group(PackLane::Chunk, &[rx, ry], None).unwrap();
    let body = assemble(PackLane::Chunk, &[group]).unwrap();
    first.packs = vec![PublishedPack::seal(
        id,
        PackDomain::for_lane(PackLane::Chunk),
        Arc::new(body),
    )];
    backend.publish(&first).unwrap();
    drop(backend);
    drop(cat);
    let fresh = Arc::new(PostgresHybridCatalog::open(&cfg).unwrap());
    let new_backend = CatalogBackend::new(fresh.clone(), ext.clone()).unwrap();
    second.packs.clear();
    second.objects[0].record_number = 1;
    let puts = *ext.puts.lock().unwrap();
    let gets = *ext.gets.lock().unwrap();
    new_backend.publish(&second).unwrap();
    let mut rows = Vec::new();
    PostgresHybridCatalog::open(&cfg)
        .unwrap()
        .locate(&[x.object_id, y.object_id], &mut rows)
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(*ext.puts.lock().unwrap(), puts);
    assert_eq!(*ext.gets.lock().unwrap(), gets);

    // Cold read of pack holding the second record succeeds.
    let mut packs_out = Vec::new();
    new_backend.read_packs(&[id], &mut packs_out).unwrap();
    assert_eq!(packs_out.len(), 1);

    // Cross-pack delta referencing winning base `x` persists object_delta_base edge.
    let (mut delta_pub, delta_loc) = make_pub(id + 1, PackLane::Chunk, 0x43);
    delta_pub.objects[0].base = Some(x.object_id);
    delta_pub.bases = vec![Some((id, 0, 0))];
    delta_pub.depths = vec![1];
    new_backend.publish(&delta_pub).unwrap();
    let mut db = postgres::Client::connect(&pg_url, postgres::NoTls).unwrap();
    let base_bytes: Vec<u8> = db
        .query_one(
            &format!(
                "SELECT base_object_id FROM {schema_name}.object_delta_base \
                 WHERE object_id = $1"
            ),
            &[&delta_loc.object_id.as_bytes().as_slice()],
        )
        .unwrap()
        .get(0);
    assert_eq!(base_bytes.as_slice(), x.object_id.as_bytes().as_slice());
}

#[test]
fn review_invalid_group_in_first_batch_and_mixed_batch() {
    let Some(pg_url) = url() else { return };
    let schema_name = format!("pr1847_case4_{}", std::process::id());
    let _guard = SchemaGuard {
        url: pg_url.clone(),
        schemas: vec![schema_name.clone()],
    };
    let ns = "s3://test-bucket/layerfs-hybrid";
    let binding = format!("pr1847-binding-4-{}", std::process::id()).into_bytes();
    let cfg = HybridPostgresConfig::new(&pg_url, &schema_name, ns, 86_400).unwrap();
    let cat = Arc::new(
        PostgresHybridCatalog::create(
            &cfg,
            StoragePolicy::frozen_default(),
            &catalog(&binding, CURSOR, 3),
        )
        .unwrap(),
    );
    let ext = CheckingExternal::new("layerfs-hybrid", cat.instance_hex(), ns)
        .bind_store_id(&cat, &pg_url);
    let backend = CatalogBackend::new(cat.clone(), ext.clone()).unwrap();
    let id = backend
        .reserve(Reserve {
            packs: 4,
            ordinals: 2,
        })
        .unwrap()
        .first_pack_id;
    let (mut first, x) = make_pub(id, PackLane::Chunk, 0x41);
    first.objects[0].group_number = 99;
    let result = backend.publish(&first);
    let mut rows = Vec::new();
    PostgresHybridCatalog::open(&cfg)
        .unwrap()
        .locate(&[x.object_id], &mut rows)
        .unwrap();
    assert!(result.is_err());
    assert!(rows.is_empty());

    // Mixed batch with one valid and one invalid location rejects atomically (0 rows, 0 PUTs).
    let puts_before = *ext.puts.lock().unwrap();
    let (mut mixed, valid_loc) = make_pub(id + 1, PackLane::Chunk, 0x44);
    let (_, mut invalid_loc) = make_pub(id + 1, PackLane::Chunk, 0x45);
    invalid_loc.record_number = 1;
    mixed.objects.push(invalid_loc);
    assert!(backend.publish(&mixed).is_err());
    let mut mixed_rows = Vec::new();
    PostgresHybridCatalog::open(&cfg)
        .unwrap()
        .locate(
            &[valid_loc.object_id, invalid_loc.object_id],
            &mut mixed_rows,
        )
        .unwrap();
    assert!(mixed_rows.is_empty());
    assert_eq!(*ext.puts.lock().unwrap(), puts_before);

    // Also test direct cat.register() bypass attempt with a prepared valid pack + bad object.
    let (valid_pub, _) = make_pub(id + 2, PackLane::Chunk, 0x46);
    let direct_ext =
        layerfs_storage::port::ConfirmedExternalPack::confirm(&ext, &valid_pub.packs[0], None)
            .unwrap();
    let mut bad_obj = valid_pub.objects[0];
    bad_obj.group_number = 99;
    let direct_batch = layerfs_storage::port::CatalogPublication::new_with_generation(
        Some(cat.external_store_id().unwrap()),
        cat.catalog_generation(),
        Vec::new(),
        vec![direct_ext],
        vec![bad_obj],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        cat.publication_bytes(),
    );
    assert!(direct_batch.is_err());
    // Inline pack with invalid group passed directly to cat.register() is also rejected in register_tx.
    let (inline_pub, mut inline_bad) = make_pub(id + 3, PackLane::Ordinary, 0x47);
    inline_bad.group_number = 99;
    let inline_batch = layerfs_storage::port::CatalogPublication::new_with_generation(
        Some(cat.external_store_id().unwrap()),
        cat.catalog_generation(),
        inline_pub.packs,
        Vec::new(),
        vec![inline_bad],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        None,
        cat.publication_bytes(),
    )
    .unwrap();
    assert!(cat.register(&inline_batch).is_err());
    let mut inline_rows = Vec::new();
    cat.locate(&[inline_bad.object_id], &mut inline_rows)
        .unwrap();
    assert!(inline_rows.is_empty());
}
