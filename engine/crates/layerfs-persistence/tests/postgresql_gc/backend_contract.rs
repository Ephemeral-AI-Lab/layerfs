//! Shared inline backend contract suite for layerfs-project#525.
//!
//! Runs the same contract assertions against both SQLite (`Normal` profile)
//! and PostgreSQL: atomic registration, duplicate IDs, missing dependencies,
//! stale heads, interrupted publication, reopen verification of tree/lineage/bytes,
//! and diagnostic integrity check.

use crate::support;

use layerfs_content::{
    construct_bytes,
    filesystem::{
        scope_for_seed,
        tree::{
            attribute::PortableMetadata,
            directory::{encode_directory_page, DirectoryPage},
            inode::{encode_inode_page, InodePage},
        },
        FilesystemRoot,
    },
    inode_leaf::{InodeKind, InodeMetadata, InodeValue},
    read_range, FinalizedObject, ObjectId, ObjectRole,
};
use layerfs_history::{
    identity::NodeId,
    records::{CommitHistoryRequest, CommitMeta, CommitOutcome, CommitRequest, CommitVia},
    BranchId, CommitId, HistoryCatalog, HistoryError, LayerId, LayerStackId,
};
use layerfs_persistence::{
    diagnostic::{Options, Outcome},
    Committer, Fused, HistoryProvider, PersistenceConfig, PostgresHandles, SqliteHandles,
    SqlitePersistenceProfile,
};
use layerfs_storage::{
    encoding::{encode_full, CompressionWorkspace},
    error::StorageError,
    location::{InodeValueRow, ObjectLocation, PackDomain, SignatureRow},
    pack::{assemble, build_group, layout::PackLane},
    port::{PackPersistence, PersistenceError, Publication, PublishedPack, Reserve},
    save::SaveProfile,
    Storage, StoragePolicy,
};
use layerfs_telemetry::timer::Timing;
use std::sync::Arc;
use support::pg::{catalog, url, Schema};
use support::Temp;

const CURSOR: [u8; 32] = [25; 32];

trait InlineBackend {
    fn storage(&self) -> Arc<dyn PackPersistence>;
    fn history(&self) -> &HistoryProvider;
    fn committer(&self) -> Committer;
    fn diagnose_clean(&self) -> Result<(), String>;
    fn reopen(self: Box<Self>) -> Box<dyn InlineBackend>;
}

struct SqliteBackend {
    _temp: Arc<Temp>,
    config: PersistenceConfig,
    binding: Vec<u8>,
    handles: SqliteHandles,
}

impl InlineBackend for SqliteBackend {
    fn storage(&self) -> Arc<dyn PackPersistence> {
        self.handles.storage.clone()
    }
    fn history(&self) -> &HistoryProvider {
        &self.handles.history
    }
    fn committer(&self) -> Committer {
        self.handles.history.committer()
    }
    fn diagnose_clean(&self) -> Result<(), String> {
        let mut failures = Vec::new();
        self.handles
            .diagnose(Options::default(), &mut |obs| {
                if matches!(obs.outcome, Outcome::Fail) {
                    failures.push(format!("{}: {}", obs.id, obs.message));
                }
            })
            .map_err(|e| format!("diagnose failed: {e:?}"))?;
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
    fn reopen(self: Box<Self>) -> Box<dyn InlineBackend> {
        let temp = self._temp;
        let config = self.config;
        let binding = self.binding;
        drop(self.handles);
        let handles = SqliteHandles::open_writable(config.clone(), &binding, CURSOR).unwrap();
        Box::new(SqliteBackend {
            _temp: temp,
            config,
            binding,
            handles,
        })
    }
}

struct PostgresBackend {
    _schema: Arc<Schema>,
    binding: Vec<u8>,
    handles: PostgresHandles,
}

impl InlineBackend for PostgresBackend {
    fn storage(&self) -> Arc<dyn PackPersistence> {
        self.handles.storage.clone()
    }
    fn history(&self) -> &HistoryProvider {
        &self.handles.history
    }
    fn committer(&self) -> Committer {
        self.handles.history.committer()
    }
    fn diagnose_clean(&self) -> Result<(), String> {
        let mut failures = Vec::new();
        self.handles
            .diagnose(Options::default(), &mut |obs| {
                if matches!(obs.outcome, Outcome::Fail) {
                    failures.push(format!("{}: {}", obs.id, obs.message));
                }
            })
            .map_err(|e| format!("diagnose failed: {e:?}"))?;
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }
    fn reopen(self: Box<Self>) -> Box<dyn InlineBackend> {
        let schema = self._schema;
        let binding = self.binding;
        drop(self.handles);
        let handles =
            PostgresHandles::open_writable(&schema.selection(), &binding, CURSOR).unwrap();
        Box::new(PostgresBackend {
            _schema: schema,
            binding,
            handles,
        })
    }
}

fn chunk_pub(pack_id: i64, tag: u8, base: Option<ObjectId>) -> (Publication, ObjectId) {
    let payload = vec![tag; 48];
    let canonical = layerfs_content::encode_whole_file_payload(&payload).unwrap();
    let id = ObjectId::for_bytes(&canonical);
    let policy = StoragePolicy::frozen_default();
    let capacities = layerfs_storage::StorageCapacities::from_policy(policy).unwrap();
    let mut ws = CompressionWorkspace::new().unwrap();
    let mut profile = SaveProfile::default();
    let record = encode_full(
        &canonical,
        ObjectRole::WholeFile,
        &capacities,
        &mut ws,
        &mut profile,
    )
    .unwrap();
    let body = Arc::new(
        assemble(
            PackLane::WholeFile,
            &[build_group(PackLane::WholeFile, &[record.record], None).unwrap()],
        )
        .unwrap(),
    );
    let pack = PublishedPack::seal(pack_id, PackDomain::Payload, body);
    let loc = ObjectLocation {
        object_id: id,
        role: ObjectRole::WholeFile,
        canonical_length: canonical.len(),
        pack_id,
        group_number: 0,
        record_number: 0,
        base,
    };
    (
        Publication {
            packs: vec![pack],
            objects: vec![loc],
            ..Publication::default()
        },
        id,
    )
}

fn save_namespace_root(
    storage: &Storage,
    scope_seed: u8,
    mtime_seconds: i64,
) -> (ObjectId, ObjectId, ObjectId) {
    let save = storage.begin_save().unwrap();
    let directory = FinalizedObject::new(
        ObjectRole::DirectoryLeaf,
        encode_directory_page(&DirectoryPage::Leaf { entries: vec![] }).unwrap(),
    )
    .unwrap();
    let directory_id = directory.id();
    save.accept(directory).unwrap();
    let inode = FinalizedObject::new(
        ObjectRole::InodeLeaf,
        encode_inode_page(&InodePage::Leaf {
            entries: vec![(
                1,
                InodeValue {
                    kind: InodeKind::Directory,
                    namespace_ref_count: 0,
                    content_root: directory_id,
                    metadata_root: InodeMetadata::Inline(PortableMetadata {
                        mode: 0o755,
                        mtime_seconds,
                        mtime_nanoseconds: 0,
                    }),
                },
            )],
        })
        .unwrap(),
    )
    .unwrap()
    .with_references(vec![directory_id]);
    let inode_id = inode.id();
    save.accept(inode).unwrap();
    let scope = scope_for_seed([scope_seed; 32]);
    let root = FilesystemRoot::new(
        layerfs_content::filesystem::root::profile_id(),
        scope,
        1,
        inode_id,
    )
    .unwrap();
    let object = FinalizedObject::new(ObjectRole::FilesystemRoot, root.encode().unwrap())
        .unwrap()
        .with_references(vec![inode_id]);
    let root_id = object.id();
    save.accept(object).unwrap();
    save.finish().unwrap();
    (root_id, scope.object(), root.profile())
}

fn save_bytes(storage: &Storage, bytes: &[u8]) -> ObjectId {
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

fn read_bytes(storage: &Storage, root: ObjectId, len: u64) -> Vec<u8> {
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

fn commit_req(
    history: &dyn HistoryCatalog,
    branch: BranchId,
    candidate: ObjectId,
) -> CommitRequest {
    let snap = history.branch_snapshot(branch).unwrap().unwrap();
    CommitRequest {
        branch,
        expected_head: snap.branch.head_commit,
        expected_base: snap.branch.base_layer,
        expected_root: snap.effective_root,
        candidate_root: candidate,
        profile: snap.profile,
        scope: snap.scope,
        second_parent: None,
        meta: CommitMeta::new(CommitVia::Files),
        force: false,
        required_head: None,
    }
}

fn run_inline_contract(backend: Box<dyn InlineBackend>, label: &str) {
    let storage = Storage::new(backend.storage()).unwrap();
    let (genesis_root, scope_obj, profile_obj) = save_namespace_root(&storage, 7, 1);
    let record = backend
        .history()
        .initialize_layerstack(&layerfs_history::StackInitialization {
            logical: 0,
            stack: LayerStackId::from_authority([1; 16]),
            name: layerfs_history::HistoryName::new("project-1").unwrap(),
            scope: scope_obj,
            profile: profile_obj,
            genesis_root,
        })
        .unwrap();
    let (stack, _genesis_layer): (LayerStackId, LayerId) = (record.id, record.head_layer);
    let branch = support::pg::branch_id(1);
    backend
        .history()
        .fork(&layerfs_history::ForkRequest {
            stack,
            branch,
            name: layerfs_history::HistoryName::new("work").unwrap(),
            source: layerfs_history::ForkSource::Layer(record.head_layer),
        })
        .unwrap();

    let alloc = backend
        .storage()
        .reserve(Reserve {
            packs: 16,
            ordinals: 16,
        })
        .unwrap();

    // 1. Atomic registration: pack + object + inode value + signature commits together.
    let (mut ok_pub, ok_id) = chunk_pub(alloc.first_pack_id, 0x11, None);
    let ok_len = ok_pub.objects[0].canonical_length;
    ok_pub.inode_values.push(InodeValueRow {
        ordinal: alloc.first_ordinal,
        value: [0xaa; 73],
    });
    ok_pub.signatures.push(SignatureRow {
        slot: 0,
        stamp: 1,
        object_id: ok_id,
        signature: [0xbb; 32],
    });
    let res = backend.storage().publish(&ok_pub).unwrap();
    assert!(res.lost.is_empty(), "{label}: first publish should win");

    // 1b. Invalid batch with duplicate pack_id stores nothing.
    let (mut dup_pack_pub, dup_pack_obj) = chunk_pub(alloc.first_pack_id + 1, 0x12, None);
    dup_pack_pub.packs.push(dup_pack_pub.packs[0].clone());
    assert_eq!(
        backend.storage().publish(&dup_pack_pub),
        Err(PersistenceError::Malformed),
        "{label}: duplicate pack_id must fail"
    );
    let mut located = Vec::new();
    backend
        .storage()
        .locate(&[dup_pack_obj], &mut located)
        .unwrap();
    assert!(located.is_empty(), "{label}: invalid batch left locator");

    // 1c. Signature referencing a missing object rolls back pack + object atomically.
    let (mut bad_sig_pub, bad_sig_obj) = chunk_pub(alloc.first_pack_id + 2, 0x13, None);
    bad_sig_pub.signatures.push(SignatureRow {
        slot: 1,
        stamp: 2,
        object_id: ObjectId::from_bytes(&[0xfe; 32]).unwrap(),
        signature: [0xcc; 32],
    });
    assert!(
        backend.storage().publish(&bad_sig_pub).is_err(),
        "{label}: missing signature target must fail"
    );
    let mut packs = Vec::new();
    assert!(
        backend
            .storage()
            .read_packs(&[alloc.first_pack_id + 2], &mut packs)
            .is_err(),
        "{label}: failed signature batch left pack"
    );
    backend
        .storage()
        .locate(&[bad_sig_obj], &mut located)
        .unwrap();
    assert!(
        located.is_empty(),
        "{label}: failed signature batch left object"
    );

    // 2. Duplicate IDs: intra-batch rejected; cross-batch preserves first writer.
    let (mut dup_obj_pub, _) = chunk_pub(alloc.first_pack_id + 3, 0x14, None);
    let first_loc = dup_obj_pub.objects[0];
    dup_obj_pub.objects.push(first_loc);
    assert_eq!(
        backend.storage().publish(&dup_obj_pub),
        Err(PersistenceError::Malformed),
        "{label}: duplicate object_id in batch must fail"
    );

    let (mut competing_pub, _) = chunk_pub(alloc.first_pack_id + 4, 0x15, None);
    competing_pub.objects[0].object_id = ok_id;
    competing_pub.objects[0].canonical_length = ok_len + 17;
    let lost_res = backend.storage().publish(&competing_pub).unwrap();
    assert_eq!(lost_res.lost, vec![ok_id], "{label}: first writer must win");
    backend.storage().locate(&[ok_id], &mut located).unwrap();
    assert_eq!(located.len(), 1);
    assert_eq!(
        located[0].location.pack_id, alloc.first_pack_id,
        "{label}: winning pack_id must not change"
    );
    assert_eq!(
        located[0].location.canonical_length, ok_len,
        "{label}: winning canonical_length must not change"
    );

    // 3. Missing dependencies: missing delta base rolls back whole batch.
    let missing_base = ObjectId::from_bytes(&[0xdd; 32]).unwrap();
    let (bad_base_pub, bad_base_obj) = chunk_pub(alloc.first_pack_id + 5, 0x16, Some(missing_base));
    assert!(
        backend.storage().publish(&bad_base_pub).is_err(),
        "{label}: missing delta base must fail"
    );
    backend
        .storage()
        .locate(&[bad_base_obj], &mut located)
        .unwrap();
    assert!(
        located.is_empty(),
        "{label}: missing base batch left object"
    );
    assert!(
        backend
            .storage()
            .read_packs(&[alloc.first_pack_id + 5], &mut packs)
            .is_err(),
        "{label}: missing base batch left pack"
    );

    // 3b. Save referencing a missing external object fails with MissingDependency.
    let missing_ref = ObjectId::from_bytes(&[0xab; 32]).unwrap();
    let save = storage.begin_save().unwrap();
    let obj_bytes = layerfs_content::object::encode_bytes_object(b"orphan-ref").unwrap();
    let object = FinalizedObject::new(ObjectRole::Chunk, obj_bytes)
        .unwrap()
        .with_references(vec![missing_ref]);
    let err = save.accept(object).and_then(|()| save.finish().map(|_| ()));
    assert!(
        matches!(err, Err(StorageError::MissingDependency { .. })),
        "{label}: expected MissingDependency, got {err:?}"
    );

    // 4. Stale heads and required_head: losing writer leaves winning tree intact.
    let (root_v1, _, _) = save_namespace_root(&storage, 7, 2);
    let data_v1: Vec<u8> = (0..180_000u32).map(|i| (i % 241) as u8).collect();
    let file_v1 = save_bytes(&storage, &data_v1);
    let req_v1 = commit_req(backend.history(), branch, root_v1);
    let c1: CommitId = match backend.history().commit_branch(&req_v1).unwrap() {
        CommitOutcome::Committed { record, .. } => record.id,
        other => panic!("{label}: expected commit v1, got {other:?}"),
    };

    // Stale expected_head via commit_branch.
    let (root_v2, _, _) = save_namespace_root(&storage, 7, 3);
    let data_v2: Vec<u8> = (0..190_000u32).map(|i| ((i * 3) % 251) as u8).collect();
    let file_v2 = save_bytes(&storage, &data_v2);
    let mut stale_req = req_v1.clone();
    stale_req.candidate_root = root_v2;
    assert!(
        matches!(
            backend.history().commit_branch(&stale_req),
            Err(HistoryError::HeadMoved(_))
        ),
        "{label}: stale expected_head must return HeadMoved"
    );

    // Fused Commit with stale expected_head returns Fused::Race and leaves head alone.
    let (fused_tail, fused_root) = chunk_pub(alloc.first_pack_id + 6, 0x17, None);
    let mut stale_fused = stale_req.clone();
    stale_fused.candidate_root = fused_root;
    assert!(
        matches!(
            backend
                .committer()
                .commit(Some(&fused_tail), stack, &stale_fused, &[]),
            Err(Fused::Race)
        ),
        "{label}: stale fused commit must return Fused::Race"
    );
    assert_eq!(
        backend
            .history()
            .branch_snapshot(branch)
            .unwrap()
            .unwrap()
            .branch
            .head_commit,
        Some(c1),
        "{label}: winning head must stay on c1"
    );

    // Stale required_head refused cleanly.
    let mut bad_req_head = commit_req(backend.history(), branch, root_v2);
    bad_req_head.required_head = Some(NodeId::Layer(bad_req_head.expected_base));
    assert!(
        matches!(
            backend.history().commit_branch(&bad_req_head),
            Err(HistoryError::HeadMoved(_))
        ),
        "{label}: mismatched required_head must fail"
    );

    // Fused Commit on current head advances cleanly to c2.
    let req_v2 = commit_req(backend.history(), branch, root_v2);
    let c2: CommitId = match backend
        .committer()
        .commit(None, stack, &req_v2, &[])
        .unwrap()
    {
        CommitOutcome::Committed { record, .. } => record.id,
        other => panic!("{label}: expected fused commit v2, got {other:?}"),
    };

    // 5. Interrupted publication: an earlier published batch survives while a
    // subsequent Save dropped before finish leaves the winning head untouched.
    let (early_wave, early_wave_obj) = chunk_pub(alloc.first_pack_id + 7, 0x18, None);
    assert!(backend
        .storage()
        .publish(&early_wave)
        .unwrap()
        .lost
        .is_empty());
    {
        let aborted = storage.begin_save().unwrap();
        let _ = Timing::disabled("aborted", |scope| {
            construct_bytes(
                storage.policy().construction(),
                &storage.policy().construction().capacities(),
                b"interrupted payload",
                &mut aborted.sink(),
                scope.child("content"),
            )
        });
        drop(aborted);
    }
    drop(storage);

    // Reopen fresh and verify winning head, content, lineage and diagnostic integrity.
    let reopened = backend.reopen();
    let snap = reopened.history().branch_snapshot(branch).unwrap().unwrap();
    assert_eq!(
        snap.branch.head_commit,
        Some(c2),
        "{label}: head after reopen"
    );
    assert_eq!(snap.effective_root, root_v2, "{label}: root after reopen");

    let mut early_loc = Vec::new();
    reopened
        .storage()
        .locate(&[early_wave_obj], &mut early_loc)
        .unwrap();
    assert_eq!(
        early_loc.len(),
        1,
        "{label}: earlier published wave should survive interrupted Save"
    );

    let hist = reopened
        .history()
        .commit_history(&CommitHistoryRequest {
            branch,
            start: None,
            cursor: None,
            limit: 10,
        })
        .unwrap();
    let ids: Vec<CommitId> = hist.records.iter().map(|c| c.id).collect();
    assert_eq!(ids, vec![c2, c1], "{label}: commit lineage after reopen");
    assert!(reopened
        .history()
        .is_ancestor(NodeId::Commit(c1), NodeId::Commit(c2))
        .unwrap());

    let fresh_storage = Storage::new(reopened.storage()).unwrap();
    assert_eq!(
        read_bytes(&fresh_storage, file_v1, data_v1.len() as u64),
        data_v1
    );
    assert_eq!(
        read_bytes(&fresh_storage, file_v2, data_v2.len() as u64),
        data_v2
    );
    reopened
        .diagnose_clean()
        .unwrap_or_else(|err| panic!("{label}: diagnose failed after reopen: {err}"));
}

#[test]
fn sqlite_inline_backend_contract() {
    let temp = Arc::new(Temp::new("backend-contract-sqlite"));
    let config = PersistenceConfig::sqlite(temp.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let binding = b"backend-contract-sqlite".to_vec();
    let handles = SqliteHandles::create(
        config.clone(),
        StoragePolicy::frozen_default(),
        &catalog(&binding, CURSOR, 3),
    )
    .unwrap();
    run_inline_contract(
        Box::new(SqliteBackend {
            _temp: temp,
            config,
            binding,
            handles,
        }),
        "sqlite",
    );
}

#[test]
fn postgresql_inline_backend_contract() {
    let Some(url) = url() else { return };
    let schema = Arc::new(Schema::new(url, "backend_contract"));
    let binding = format!("backend-contract-pg-{}", std::process::id()).into_bytes();
    let handles = PostgresHandles::create(
        &schema.selection(),
        StoragePolicy::frozen_default(),
        &catalog(&binding, CURSOR, 3),
    )
    .unwrap();
    run_inline_contract(
        Box::new(PostgresBackend {
            _schema: schema,
            binding,
            handles,
        }),
        "postgresql",
    );
}
