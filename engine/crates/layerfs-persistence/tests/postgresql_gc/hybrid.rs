use super::*;
use layerfs_persistence::{HybridBlobConfig, SynchronousCommit};
use layerfs_storage::{
    location::PackInfo,
    port::{
        AcquiredPackRead, GroupRead, GroupReadAnswer, PackRange, PackReadChoice, PackReadPlan,
        PersistedPackRead, PersistenceError,
    },
};
use std::env;

fn config(prefix: &str) -> HybridBlobConfig {
    HybridBlobConfig::new(
        &format!("minio://layerfs-packs/{prefix}"),
        &env::var("LAYERFS_TEST_MINIO").unwrap(),
        "us-east-1",
        &env::var("MINIO_ROOT_USER").unwrap(),
        &env::var("MINIO_ROOT_PASSWORD").unwrap(),
    )
    .unwrap()
    .with_retention_seconds(0)
}

struct Plan(PackRange);
impl PackReadPlan for Plan {
    fn select(&mut self, _: PackInfo, _: &[u8]) -> Result<PackReadChoice, PersistenceError> {
        Ok(PackReadChoice::Ranges(vec![self.0]))
    }
}
fn operator() -> opendal_core::Operator {
    use opendal_service_s3::{reqsign_aws_v4::StaticCredentialProvider, S3};
    let op = opendal_core::Operator::new(
        S3::default()
            .bucket("layerfs-packs")
            .region("us-east-1")
            .endpoint(&env::var("LAYERFS_TEST_MINIO").unwrap())
            .disable_config_load()
            .disable_ec2_metadata()
            .credential_provider(StaticCredentialProvider::new(
                &env::var("MINIO_ROOT_USER").unwrap(),
                &env::var("MINIO_ROOT_PASSWORD").unwrap(),
            )),
    )
    .unwrap();
    let ctx = op
        .context()
        .with_http_transport(opendal_core::HttpTransporter::new(
            opendal_http_transport_reqwest::ReqwestTransport::new(reqwest::Client::new()),
        ));
    op.with_context(ctx)
}
fn key(f: &Fixture, id: i64) -> String {
    f.schema.client().query_one("SELECT 'packs/'||encode(store_instance_id,'hex')||'/'||lpad(to_hex(pack_id),16,'0')||'-'||encode(digest,'hex')||'.lfpack' FROM pack,store_policy WHERE pack_id=$1",&[&id]).unwrap().get(0)
}

#[test]
fn hybrid_reads_retirement_and_doctor() {
    let (Some(url), Ok(_)) = (url(), env::var("LAYERFS_TEST_MINIO")) else {
        eprintln!("NOT_RUN: needs PostgreSQL + MinIO");
        return;
    };
    let mut schema = Schema::new(&url, "hybrid");
    schema.selection.blobs = Some(config("packs"));
    let handles = schema.create();
    let f = Fixture {
        schema,
        handles,
        policy: StoragePolicy::frozen_default(),
    };
    let s = &f.schema.selection;
    for wrong in [
        s.clone().with_blobs(config("other")),
        s.clone().with_synchronous_commit(SynchronousCommit::Off),
        PostgresSelection::new(&url, &s.schema),
    ] {
        assert!(PostgresHandles::open_writable(&wrong, &f.schema.binding, CURSOR).is_err());
    }
    let file = |seed| {
        FinalizedObject::new(
            ObjectRole::WholeFile,
            encode_whole_file_payload(&pseudo_bytes(4096, seed)).unwrap(),
        )
        .unwrap()
    };
    let live = file(1);
    let (id, body) = publish_groups(&f, &[live.clone(), file(2)]);
    let old = key(&f, id);
    let dead = whole_file(&f, &pseudo_bytes(65536, 3));
    let gone = key(&f, pack_of(&f.schema, dead).unwrap());
    initialize(&f.handles, 1, tree(&f, live.id(), 1));
    let store = &f.handles.storage;
    let mut packs = Vec::new();
    store.read_packs(&[id], &mut packs).unwrap();
    assert_eq!(packs[0].body(), body);
    let info = packs[0].info();
    let range = PackRange {
        offset: 105,
        length: 64,
    };
    let expected = body[105..169].to_vec();
    let mut plan = Plan(range);
    let PersistedPackRead::Ranges(selected) = store.read_pack_selection(id, &mut plan).unwrap()
    else {
        panic!()
    };
    assert_eq!(selected.ranges()[0].1, expected);
    let AcquiredPackRead::Units(scoped) = store.read_scoped_pack(id, &mut plan).unwrap() else {
        panic!()
    };
    assert_eq!(scoped.ranges()[0].1, expected);
    let read = GroupRead {
        pack: info,
        ranges: vec![range],
        short: false,
    };
    let mut ordinary = Vec::new();
    store
        .read_groups(
            &[GroupRead {
                pack: info,
                ranges: vec![PackRange {
                    offset: info.length - 5,
                    length: 100,
                }],
                short: true,
            }],
            &mut ordinary,
        )
        .unwrap();
    assert_eq!(
        ordinary[0],
        GroupReadAnswer::Ranges(vec![body[body.len() - 5..].to_vec()])
    );
    let mut classified = Vec::new();
    let bad = HybridBlobConfig::new(
        "minio://layerfs-packs/packs",
        &env::var("LAYERFS_TEST_MINIO").unwrap(),
        "us-east-1",
        &env::var("MINIO_ROOT_USER").unwrap(),
        "invalid-test-credential",
    )
    .unwrap();
    let denied =
        PostgresHandles::open_read_only(&s.clone().with_blobs(bad), &f.schema.binding, CURSOR)
            .unwrap();
    assert_eq!(
        denied
            .storage
            .read_groups_classified(std::slice::from_ref(&read), &mut classified),
        Err(PersistenceError::BackendUnavailable)
    );
    assert!(classified.is_empty());
    let beyond = GroupRead {
        pack: info,
        short: true,
        ranges: vec![
            PackRange {
                offset: info.length - 2,
                length: 2,
            },
            PackRange {
                offset: info.length,
                length: 1,
            },
        ],
    };
    store
        .read_groups(std::slice::from_ref(&beyond), &mut ordinary)
        .unwrap();
    assert_eq!(
        ordinary[0],
        GroupReadAnswer::Ranges(vec![body[body.len() - 2..].to_vec(), vec![]])
    );
    let missing = GroupRead {
        pack: PackInfo {
            pack_id: 99999,
            ..info
        },
        ..read.clone()
    };
    store
        .read_groups_classified(&[missing, beyond, read], &mut classified)
        .unwrap();
    assert_eq!(
        classified,
        vec![
            Err(PersistenceError::Missing),
            Err(PersistenceError::Malformed),
            Ok(GroupReadAnswer::Ranges(vec![expected]))
        ]
    );
    assert!(store.external_reads() > 0);
    let before = store.external_reads();
    f.handles.history.mark_gc().unwrap();
    assert_eq!(store.external_reads() - before, 0);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let op = operator();
    assert!(f
        .handles
        .compact(&request_at(73, CompactFailpoint::PostgresAfterBuild))
        .is_err());
    assert_eq!(
        f.schema
            .count_where("SELECT count(*) FROM {s}.gc_blob_retirement_batch WHERE state=0"),
        1
    );
    assert_eq!(key(&f, id), old);
    assert_eq!(rt.block_on(op.read(&old)).unwrap().to_vec(), body);
    assert!(f
        .handles
        .compact(&request_at(74, CompactFailpoint::PostgresAfterSwap))
        .is_err());
    assert_eq!(
        f.schema
            .count_where("SELECT count(*) FROM {s}.gc_blob_retirement_batch WHERE state=1"),
        1
    );
    // Simulate a crash between the first successful DELETE and PG acknowledgement.
    rt.block_on(op.delete(&gone)).unwrap();
    assert_eq!(
        f.handles.compact(&request(75)).unwrap().path,
        CompactPath::Rebuild
    );
    let new = key(&f, id);
    assert_ne!(old, new);
    for retired in [old, gone] {
        assert_eq!(
            rt.block_on(op.read(&retired)).unwrap_err().kind(),
            opendal_core::ErrorKind::NotFound
        );
    }
    assert_eq!(
        f.schema
            .count_where("SELECT count(*) FROM {s}.gc_blob_retirement_batch WHERE state=2"),
        2
    );
    let reopened = f.schema.open();
    assert_eq!(
        Storage::new(reopened.storage.clone())
            .unwrap()
            .reader()
            .unwrap()
            .read_objects(&[live.id()])
            .unwrap()[0],
        live.canonical()
    );
    assert_doctor_clean(&reopened);
    let mut admin = f.schema.client();
    admin
        .batch_execute("BEGIN; ALTER TABLE pack DISABLE TRIGGER pack_immutable")
        .unwrap();
    let directory: Vec<u8> = admin
        .query_one("SELECT directory FROM pack WHERE pack_id=$1", &[&id])
        .unwrap()
        .get(0);
    admin
        .execute(
            "UPDATE pack SET directory=set_byte(directory,0,255) WHERE pack_id=$1",
            &[&id],
        )
        .unwrap();
    admin
        .batch_execute("ALTER TABLE pack ENABLE TRIGGER pack_immutable; COMMIT")
        .unwrap();
    assert_eq!(
        reopened.verify_payloads(Options::default()),
        Err(PersistenceError::Malformed)
    );
    admin
        .batch_execute("BEGIN; ALTER TABLE pack DISABLE TRIGGER pack_immutable")
        .unwrap();
    admin
        .execute(
            "UPDATE pack SET directory=$2 WHERE pack_id=$1",
            &[&id, &directory],
        )
        .unwrap();
    admin
        .batch_execute("ALTER TABLE pack ENABLE TRIGGER pack_immutable; COMMIT")
        .unwrap();
    reopened.verify_payloads(Options::default()).unwrap();
    // A same-length conflicting object must not be trusted or overwritten.
    let original = rt.block_on(op.read(&new)).unwrap().to_vec();
    let mut corrupt = original.clone();
    corrupt[50] ^= 1;
    let reserved = reopened
        .storage
        .reserve(Reserve {
            packs: 1,
            ordinals: 0,
        })
        .unwrap()
        .first_pack_id;
    let conflict = new.replace(&format!("/{id:016x}-"), &format!("/{reserved:016x}-"));
    rt.block_on(op.write(&conflict, corrupt.clone())).unwrap();
    let batch = Publication {
        packs: vec![PublishedPack::seal(
            reserved,
            PackDomain::Payload,
            Arc::new(original),
        )],
        objects: vec![ObjectLocation {
            object_id: live.id(),
            role: live.role(),
            canonical_length: live.canonical_len(),
            pack_id: reserved,
            group_number: 0,
            record_number: 0,
            base: None,
        }],
        ..Publication::default()
    };
    let puts = reopened.storage.external_puts();
    assert!(matches!(
        reopened.storage.publish(&batch),
        Err(PersistenceError::Malformed)
    ));
    assert_eq!(reopened.storage.external_puts(), puts + 1);
    assert_eq!(rt.block_on(op.read(&conflict)).unwrap().to_vec(), corrupt);
    assert_eq!(
        f.schema.count_where(&format!(
            "SELECT count(*) FROM pack WHERE pack_id={reserved}"
        )),
        0
    );
    rt.block_on(op.delete(&conflict)).unwrap();
    rt.block_on(op.write(&new, corrupt)).unwrap();
    assert!(matches!(
        reopened.storage.read_pack_selection(id, &mut plan),
        Err(PersistenceError::Malformed)
    ));
    assert!(audit(&reopened).iter().any(|o| o.outcome == Outcome::Fail));
    rt.block_on(op.delete(&new)).unwrap();
    assert!(audit(&reopened).iter().any(|o| o.outcome == Outcome::Fail));
}
#[test]
fn hybrid_keeps_delta_bases_and_defers_retired_payloads() {
    let (Some(url), Ok(_)) = (url(), env::var("LAYERFS_TEST_MINIO")) else {
        eprintln!("NOT_RUN: needs PostgreSQL + MinIO");
        return;
    };
    let mut schema = Schema::new(&url, "hybrid_delta");
    schema.selection.blobs = Some(config("packs").with_retention_seconds(3600));
    let handles = schema.create();
    let f = Fixture {
        schema,
        handles,
        policy: StoragePolicy::frozen_default(),
    };
    let ids = rebuild_fixture(&f);
    assert_eq!(f.schema.count("object_delta_base"), 2);
    let dead = key(&f, pack_of(&f.schema, ids.objects_dead[0]).unwrap());
    let before = f.handles.storage.external_reads();
    let _ = f.handles.history.mark_gc().unwrap();
    assert_eq!(f.handles.storage.external_reads(), before);
    let receipt = f.handles.compact(&request(61)).unwrap();
    assert_eq!(receipt.kept_waste.delta_base_references.len(), 2);
    let reopened = f.schema.open();
    assert_eq!(f.schema.count("object_delta_base"), 2);
    assert!(ids
        .delta_bases_sorted
        .iter()
        .all(|&id| located(&reopened, id)));
    Storage::new(reopened.storage.clone())
        .unwrap()
        .reader()
        .unwrap()
        .read_objects(&[ids.delta_target])
        .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let op = operator();
    assert!(rt.block_on(op.read(&dead)).is_ok());
    let mut admin = f.schema.client();
    admin.batch_execute("UPDATE gc_blob_retirement_batch SET retired_at=clock_timestamp()-interval '2 hours',retired_generation=retired_generation+1").unwrap();
    reopened.compact(&request(62)).unwrap();
    assert!(rt.block_on(op.read(&dead)).is_ok());
    admin.batch_execute("UPDATE gc_blob_retirement_batch SET retired_generation=retired_generation-1 WHERE state=1").unwrap();
    reopened.compact(&request(63)).unwrap();
    assert_eq!(
        rt.block_on(op.read(&dead)).unwrap_err().kind(),
        opendal_core::ErrorKind::NotFound
    );
    assert_doctor_clean(&reopened);
}
