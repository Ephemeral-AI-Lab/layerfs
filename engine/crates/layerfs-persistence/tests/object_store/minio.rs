//! A SQLite stand-in for the Durable Object and an independent cold reader.
use super::*;
use http::{Method, Request, Response};
use layerfs_content::{
    encode_whole_file_payload, file::mapping::encode_chunk_object,
    filesystem::name::symlink::SymlinkTarget, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    object_store, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::{
    encoding::{encode_full, CompressionWorkspace},
    location::{ObjectLocation, PackInfo},
    pack::{assemble, build_group, group_view, parse_header, PackLane},
    port::{ObjectKey, PackPersistence, Publication},
    save::SaveProfile,
    Storage, StorageCapacities, StoragePolicy,
};
use opendal_core::{Buffer, HttpBody, HttpTransport, HttpTransporter};
use rusqlite::{params, Connection};
use std::{env, fs, path::Path, sync::mpsc};

struct Observe {
    http: HttpTransporter,
    events: mpsc::Sender<(Method, u16)>,
}

impl HttpTransport for Observe {
    async fn fetch(&self, req: Request<Buffer>) -> opendal_core::Result<Response<HttpBody>> {
        let method = req.method().clone();
        let response = self.http.fetch(req).await?;
        self.events
            .send((method, response.status().as_u16()))
            .unwrap();
        Ok(response)
    }
}

// A 1 MiB whole-file cutoff lets the real encoder select Singleton for
// an incompressible file larger than a regular 256 KiB pack.
const POLICY: StoragePolicy = StoragePolicy::new(1, 1_048_576, 8, 4);

fn pack(id: i64, lane: PackLane) -> (FinalizedObject, PublishedPack) {
    let (role, canonical) = match lane {
        PackLane::Ordinary => (
            ObjectRole::Symlink,
            SymlinkTarget::new(b"docs/index".to_vec())
                .unwrap()
                .encode()
                .unwrap(),
        ),
        PackLane::Chunk => (ObjectRole::Chunk, encode_chunk_object(&[42; 8192]).unwrap()),
        PackLane::WholeFile => (
            ObjectRole::WholeFile,
            encode_whole_file_payload(b"small file").unwrap(),
        ),
        PackLane::Singleton => {
            let mut raw = vec![0; 300 * 1024];
            blake3::Hasher::new()
                .update(&id.to_le_bytes())
                .finalize_xof()
                .fill(&mut raw);
            (
                ObjectRole::WholeFile,
                encode_whole_file_payload(&raw).unwrap(),
            )
        }
    };
    let object = FinalizedObject::new(role, canonical).unwrap();
    let mut codec = CompressionWorkspace::new().unwrap();
    let record = encode_full(
        object.canonical(),
        role,
        &StorageCapacities::from_policy(POLICY).unwrap(),
        &mut codec,
        &mut SaveProfile::default(),
    )
    .unwrap();
    assert_eq!(record.lane, lane);
    let group = build_group(lane, &[record.record], Some(&mut codec)).unwrap();
    let body = assemble(lane, &[group]).unwrap();
    (
        object,
        PublishedPack::seal(id, PackDomain::for_lane(lane), body.into()),
    )
}

fn publish(store: &CloudflareObjectStore, path: &Path) -> u64 {
    let db = Connection::open(path).unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
        CREATE TABLE catalog(seq INTEGER NOT NULL);
        INSERT INTO catalog VALUES (0);
        CREATE TABLE packs(id INTEGER PRIMARY KEY, digest BLOB UNIQUE, size INTEGER,
            object_id BLOB, role INTEGER, canonical_size INTEGER);
        BEGIN;",
    )
    .unwrap();
    let mut transfer = Vec::new();
    for (i, lane) in [
        PackLane::Ordinary,
        PackLane::WholeFile,
        PackLane::Chunk,
        PackLane::Singleton,
    ]
    .into_iter()
    .enumerate()
    {
        let id = i as i64 + 1;
        let (object, pack) = pack(id, lane);
        store.put_pack(&pack, deadline()).unwrap();
        let info = pack.info();
        db.execute(
            "INSERT INTO packs VALUES(?,?,?,?,?,?)",
            params![
                id,
                info.key.as_bytes(),
                info.length as i64,
                object.id().as_bytes(),
                object.role().code(),
                object.canonical_len() as i64
            ],
        )
        .unwrap();
        transfer.extend_from_slice(pack.body());
        if lane == PackLane::Chunk {
            let header = parse_header(pack.body()).unwrap();
            let view = group_view(pack.body(), header, 0).unwrap();
            let group = PackRange {
                offset: view.start,
                length: view.end - view.start,
            };
            assert_eq!(
                store.get_pack_ranges(&info, &[group], false).unwrap(),
                [pack.body()[view.start..view.end].to_vec()]
            );
            let past = PackRange {
                offset: info.length - 2,
                length: 4,
            };
            let eof = PackRange {
                offset: info.length + 2,
                length: 1,
            };
            assert_eq!(
                store.get_pack_ranges(&info, &[past], false),
                Err(ObjectStoreError::Invalid)
            );
            assert_eq!(
                store.get_pack_ranges(&info, &[past, eof], true).unwrap(),
                [pack.body()[info.length - 2..].to_vec(), vec![]]
            );
        }
    }
    db.execute_batch("UPDATE catalog SET seq=seq+1; COMMIT;")
        .unwrap();
    let seq = sequence(&db);
    db.close().unwrap();
    store
        .put_snapshot(seq, &fs::read(path).unwrap(), deadline())
        .unwrap();
    let digest = ObjectKey::for_bytes(&transfer);
    store.put_transfer(digest, &transfer, deadline()).unwrap();
    assert_eq!(store.get_transfer(digest).unwrap(), transfer);
    store.delete_transfer(digest).unwrap();
    assert_eq!(store.get_transfer(digest), Err(ObjectStoreError::Missing));
    seq
}

fn sequence(db: &Connection) -> u64 {
    db.query_row("SELECT seq FROM catalog", [], |r| {
        r.get::<_, u32>(0).map(u64::from)
    })
    .unwrap()
}

fn restore(store: &CloudflareObjectStore, seq: u64) -> Vec<ObjectKey> {
    let cold = support::Temp::new("cold");
    let image = cold.join("catalog.db");
    fs::write(&image, store.get_snapshot(seq).unwrap()).unwrap();
    let db = Connection::open(image).unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
    db.execute_batch("PRAGMA synchronous=NORMAL;").unwrap();
    assert_eq!(sequence(&db), seq);

    // Use the real Storage reader to decode the downloaded physical records.
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(cold.join("cache.db"))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        POLICY,
        &HistoryCatalogConfig {
            binding_key: b"cold".to_vec(),
            cursor_key: [17; 32],
            incarnation: 1,
        },
    )
    .unwrap();
    let mut publication = Publication::default();
    let mut stmt = db
        .prepare("SELECT id, digest, size, object_id, role, canonical_size FROM packs ORDER BY id")
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let role = ObjectRole::from_code(row.get(4).unwrap()).unwrap();
        let info = PackInfo {
            pack_id: row.get(0).unwrap(),
            domain: PackDomain::for_lane(PackLane::for_role(role)),
            key: ObjectKey::from_bytes(row.get(1).unwrap()),
            length: row.get::<_, u32>(2).unwrap() as usize,
        };
        let (_, body) = store.get_pack(&info).unwrap().into_parts();
        publication
            .packs
            .push(PublishedPack::seal(info.pack_id, info.domain, body.into()));
        publication.objects.push(ObjectLocation {
            object_id: ObjectId::from_bytes(&row.get::<_, Vec<u8>>(3).unwrap()).unwrap(),
            role,
            canonical_length: row.get::<_, u32>(5).unwrap() as usize,
            pack_id: info.pack_id,
            group_number: 0,
            record_number: 0,
            base: None,
        });
    }
    assert_eq!(publication.packs.len(), 4);
    handles.storage.publish(&publication).unwrap();
    let storage = Storage::new(handles.storage.clone()).unwrap();
    let ids: Vec<_> = publication.objects.iter().map(|o| o.object_id).collect();
    let objects = storage.reader().unwrap().read_objects(&ids).unwrap();
    assert_eq!(objects.len(), 4);
    for (canonical, expected) in objects.iter().zip(ids) {
        assert_eq!(ObjectId::for_bytes(canonical), expected);
    }
    publication.packs.iter().map(|p| p.info().key).collect()
}

#[test]
#[ignore = "needs LAYERFS_TEST_MINIO, MINIO_ROOT_USER, MINIO_ROOT_PASSWORD and layerfs-packs"]
fn bootstrap_and_audit_all_pack_lanes() {
    let prefix = format!("cloudflare-{}", std::process::id());
    let config = CloudflareR2Config {
        account_id: "",
        jurisdiction: "",
        bucket: "layerfs-packs",
        prefix: &prefix,
        endpoint: Some(&env::var("LAYERFS_TEST_MINIO").unwrap()),
        access_key: &env::var("MINIO_ROOT_USER").unwrap(),
        secret_key: &env::var("MINIO_ROOT_PASSWORD").unwrap(),
    };
    let seq = {
        let source = support::Temp::new("authority");
        let store = CloudflareObjectStore::connect(&config).unwrap();
        publish(&store, &source.join("catalog.db"))
    };
    let timeout = Duration::from_secs(5);
    let http = object_store::transport(timeout, timeout, Some(timeout)).unwrap();
    let (events, seen) = mpsc::channel();
    let store = CloudflareObjectStore::with_transport(
        &config,
        HttpTransporter::new(Observe {
            http: http.clone(),
            events,
        }),
    )
    .unwrap();
    let keys = restore(&store, seq);
    assert_eq!(
        seen.try_iter().collect::<Vec<_>>(),
        vec![(Method::GET, 200); 5]
    );
    let (_, orphan) = pack(5, PackLane::Singleton);
    store.put_pack(&orphan, deadline()).unwrap();
    store.put_pack(&orphan, deadline()).unwrap();
    assert_eq!(
        seen.try_iter().collect::<Vec<_>>(),
        [(Method::PUT, 200), (Method::PUT, 412), (Method::GET, 200)]
    );
    let listed = store.list_packs(1).unwrap();
    assert_eq!(listed.len(), 5);
    let extra: Vec<_> = listed.into_iter().filter(|k| !keys.contains(k)).collect();
    assert_eq!(extra, [orphan.info().key]);

    // Overwrite the immutable key out of band without changing its length.
    let raw = object_store::operator(config.builder().unwrap(), http).unwrap();
    let hex: String = orphan
        .info()
        .key
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(raw.write(&format!("packs/{hex}"), vec![0; orphan.info().length]))
        .unwrap();
    assert_eq!(
        store.put_pack(&orphan, deadline()),
        Err(ObjectStoreError::Integrity)
    );
    assert_eq!(
        store.get_pack(&orphan.info()),
        Err(ObjectStoreError::Integrity)
    );
    store.delete_pack(extra[0]).unwrap();
    store.delete_pack(extra[0]).unwrap();
    assert_eq!(
        store.get_pack(&orphan.info()),
        Err(ObjectStoreError::Missing)
    );
    for digest in keys {
        store.delete_pack(digest).unwrap();
    }
    assert!(store.list_packs(1).unwrap().is_empty());
    store.delete_snapshot(seq).unwrap();
    assert_eq!(store.get_snapshot(seq), Err(ObjectStoreError::Missing));
}
