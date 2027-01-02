//! Store cache isolation and unpublished Commit candidate validation (#1958).
#![cfg(any(target_os = "linux", target_os = "macos"))]

use crate::installed;
use layerfs_content::filesystem::{FilesystemRootId, PathName};
use layerfs_content::{
    construct_bytes, AuthenticatedObjects, ConstructionPolicy, ContentResult, FinalizedConsumer,
    FinalizedObject, ObjectId,
};
use layerfs_history::{BranchId, BranchSnapshot, HistoryName, LayerStackId};
use layerfs_overlay::{Overlay, ProfileConfig};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_store_service::store::checked_base;
use layerfs_store_service::StoreService;
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{
    BaseView, CanonicalCache, CanonicalClient, InodeSerials, Operation, Outcome, Position, Time,
    Workspace, WorkspaceResult,
};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const EDITED: &[u8] = b"shared-base-text-for-isolation-test\n";
const LARGE_LEN: usize = 512 * 1024;

fn source(root: &Path) -> usize {
    std::fs::write(root.join("edited.txt"), EDITED).unwrap();
    let body: Vec<u8> = (0..LARGE_LEN)
        .map(|i| (i.wrapping_mul(31) as u8) ^ 0x5A)
        .collect();
    std::fs::write(root.join("large.bin"), body).unwrap();
    2
}

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

fn call(service: &StoreService, method: &str, fields: Vec<(&str, SdkValue)>) -> SdkValue {
    let fields = fields.into_iter().chain([("project", text("installed"))]);
    layerfs_store_service::families::call(
        service,
        &SdkCall {
            method: method.to_owned(),
            args: SdkValue::Map(fields.map(|(k, v)| (k.to_owned(), v)).collect()),
        },
    )
    .unwrap_or_else(|refusal| panic!("{method} refused: {refusal:?}"))
}

fn open(fixture: &installed::Fixture, overlay_name: &str) -> StoreService {
    StoreService::open_direct(
        &fixture.config.path,
        installed::BINDING,
        installed::CURSOR,
        &fixture.directory.join(overlay_name),
    )
    .unwrap()
}

fn snapshot(service: &StoreService, branch: BranchId) -> BranchSnapshot {
    service
        .store
        .published(|history| history.branch_snapshot_with_stack_name(branch))
        .unwrap()
        .unwrap()
        .0
}

fn work_branch() -> BranchId {
    BranchId::named(
        LayerStackId::from_authority([23; 16]),
        &HistoryName::new("work").unwrap(),
    )
}

fn read_all(base: &BaseView, serial: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut off = 0u64;
    loop {
        let mut piece = Vec::new();
        base.plan_read(serial, off, 128 * 1024)
            .unwrap()
            .emit(&mut piece)
            .unwrap();
        if piece.is_empty() {
            return out;
        }
        off += piece.len() as u64;
        out.extend(piece);
    }
}

#[test]
fn cross_store_isolation_matching_ids_after_publish_replace_and_rebind() {
    let fa = installed::Fixture::built("cache-iso-a", source);
    let fb = installed::Fixture::built("cache-iso-b", source);
    let sa = open(&fa, "ov-a.sqlite");
    let sb = open(&fb, "ov-b.sqlite");

    let snap_a = snapshot(&sa, fa.branch);
    let snap_b = snapshot(&sb, fb.branch);
    let pa = sa.store.ports(snap_a.scope);
    let pb = sb.store.ports(snap_b.scope);
    let ba = checked_base(pa.client(), &snap_a).unwrap();
    let bb = checked_base(pb.client(), &snap_b).unwrap();

    // Identical content produces matching ObjectIds across both Stores.
    let name_edited = PathName::new("edited.txt").unwrap();
    let edited_a = ba
        .child(ba.root().root_inode().serial(), &name_edited)
        .unwrap();
    let edited_b = bb
        .child(bb.root().root_inode().serial(), &name_edited)
        .unwrap();
    assert_eq!(edited_a.value.content_root, edited_b.value.content_root);
    let shared_id = edited_a.value.content_root;

    // Warm shared_id in store_a and confirm hit on reread in store_a.
    let _ = pa.client().read_canonical_shared(shared_id).unwrap();
    let hits_before = sa.store.cache_work().unwrap().cache_hits;
    let _ = pa.client().read_canonical_shared(shared_id).unwrap();
    assert_eq!(sa.store.cache_work().unwrap().cache_hits, hits_before + 1);

    // Cold read of the identical ObjectId in store_b must miss and hit store_b's backend.
    let b_before = sb.store.cache_work().unwrap();
    let b_work_before = sb.store.work();
    let bytes_b = pb.client().read_canonical_shared(shared_id).unwrap();
    let b_after = sb.store.cache_work().unwrap();
    let b_work_after = sb.store.work();
    assert_eq!(b_after.cache_hits, b_before.cache_hits);
    assert_eq!(b_after.cache_misses, b_before.cache_misses + 1);
    assert!(b_work_after.object_batches > b_work_before.object_batches);
    assert!(bytes_b.len() >= EDITED.len());

    // Fork, publish divergent bytes on store_a, rebind ba to the new root.
    call(&sa, "branch.fork", vec![("name", text("work"))]);
    let published = b"published-on-store-a-only\n";
    let answer = call(
        &sa,
        "file.write",
        vec![
            ("branch", text("work")),
            ("path", text("/edited.txt")),
            ("bytes", SdkValue::Bytes(published.to_vec())),
        ],
    );
    assert_eq!(answer.get_text("kind"), Some("Committed"));
    let work_a = snapshot(&sa, work_branch());
    let ba_work = checked_base(pa.client(), &work_a).unwrap();
    let new_edited_a = ba_work
        .child(ba_work.root().root_inode().serial(), &name_edited)
        .unwrap();
    assert_eq!(read_all(&ba_work, new_edited_a.serial), published);

    // Replace/rebind store_b back to main and verify zero exposure of store_a's bytes.
    let bb_rebound = checked_base(pb.client(), &snap_b).unwrap();
    let check_b = bb_rebound
        .child(bb_rebound.root().root_inode().serial(), &name_edited)
        .unwrap();
    assert_eq!(read_all(&bb_rebound, check_b.serial), EDITED);

    // Confirm store_b never received store_a's published object ID.
    let cached_b = pb
        .client()
        .cached_canonical_batch(&[new_edited_a.value.content_root], 1024 * 1024)
        .unwrap();
    assert!(cached_b[0].is_none());

    sa.close().unwrap();
    sb.close().unwrap();
    let _ = std::fs::remove_dir_all(&fa.directory);
    let _ = std::fs::remove_dir_all(&fb.directory);
}

struct SeqSerials(AtomicU64);
impl InodeSerials for SeqSerials {
    fn reserve(&self, count: u64) -> WorkspaceResult<(u64, u64)> {
        let start = self.0.fetch_add(count, Ordering::Relaxed);
        Ok((start, start + count))
    }
}

#[test]
fn divergent_private_overlays_never_leak_through_shared_store_cache() {
    let fixture = installed::Fixture::built("cache-iso-overlay", source);
    let service = open(&fixture, "ov-main.sqlite");
    let snap = snapshot(&service, fixture.branch);
    let ports = service.store.ports(snap.scope);
    let base = checked_base(ports.client(), &snap).unwrap();
    let scope = base.root().scope();
    let edited = base
        .child(
            base.root().root_inode().serial(),
            &PathName::new("edited.txt").unwrap(),
        )
        .unwrap();
    let large = base
        .child(
            base.root().root_inode().serial(),
            &PathName::new("large.bin").unwrap(),
        )
        .unwrap();

    let ov1 = Overlay::create(
        &fixture.directory.join("w1.sqlite"),
        ProfileConfig::default(),
    )
    .unwrap();
    let ov2 = Overlay::create(
        &fixture.directory.join("w2.sqlite"),
        ProfileConfig::default(),
    )
    .unwrap();
    let w1 = Workspace::open(
        &ov1,
        ports.client(),
        FilesystemRootId(snap.effective_root),
        scope,
        [1; 32],
    )
    .unwrap();
    let w2 = Workspace::open(
        &ov2,
        ports.client(),
        FilesystemRootId(snap.effective_root),
        scope,
        [2; 32],
    )
    .unwrap();
    let alloc = SeqSerials(AtomicU64::new(100_000));
    let now = Time {
        seconds: 1,
        nanoseconds: 0,
    };

    for (w, ov, owner, payload) in [
        (&w1, &ov1, 1u64, b"private-overlay-w1".as_slice()),
        (&w2, &ov2, 2u64, b"private-overlay-w2-longer".as_slice()),
    ] {
        let src_tok = ov.acquire_base_source(owner).unwrap();
        let src = w.view_for_source(src_tok).unwrap();
        let out = w
            .mutate(
                ov,
                &alloc,
                &src,
                Operation::Write {
                    serial: edited.serial,
                    position: Position::At(0),
                    data: payload.into(),
                },
                now,
            )
            .unwrap();
        assert!(matches!(out, Outcome::Applied { .. }));
        ov.release_base_source(src_tok).unwrap();
    }

    let t1 = ov1.acquire_base_source(3).unwrap();
    let t2 = ov2.acquire_base_source(4).unwrap();
    let s1 = w1.view_for_source(t1).unwrap();
    let s2 = w2.view_for_source(t2).unwrap();
    let mut b1 = Vec::new();
    let mut b2 = Vec::new();
    s1.read(&ov1, edited.serial, 0, 1024, &mut b1).unwrap();
    s2.read(&ov2, edited.serial, 0, 1024, &mut b2).unwrap();
    assert!(b1.starts_with(b"private-overlay-w1"));
    assert!(b2.starts_with(b"private-overlay-w2-longer"));
    assert_ne!(b1, b2);

    let mut l1 = Vec::new();
    let mut l2 = Vec::new();
    s1.read(&ov1, large.serial, 0, 64 * 1024, &mut l1).unwrap();
    s2.read(&ov2, large.serial, 0, 64 * 1024, &mut l2).unwrap();
    assert_eq!(l1, l2);
    ov1.release_base_source(t1).unwrap();
    ov2.release_base_source(t2).unwrap();

    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&fixture.directory);
}

struct CaptureObjects(Vec<FinalizedObject>);
impl FinalizedConsumer for CaptureObjects {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.0.push(object);
        Ok(())
    }
}

struct FailUpstream;
impl AuthenticatedObjects for FailUpstream {
    fn read_canonical_batch(&self, _ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        Err(layerfs_content::ContentError::MissingObject)
    }
}

#[test]
fn unpublished_commit_candidate_and_abandoned_staged_objects_never_seed_shared_cache() {
    let fixture = installed::Fixture::built("cache-iso-cand", source);
    let service = open(&fixture, "ov-cand.sqlite");
    let snap = snapshot(&service, fixture.branch);
    let shared = Arc::new(CanonicalCache::new(16 * 1024 * 1024));
    let mut sink = CaptureObjects(Vec::new());
    let policy = ConstructionPolicy::frozen_default();
    let candidate_bytes: Vec<u8> = (0usize..256 * 1024)
        .map(|i| (i.wrapping_mul(31) as u8) ^ 0x42)
        .collect();
    let built = Timing::disabled("cand", |sc| {
        construct_bytes(
            policy,
            &policy.capacities(),
            &candidate_bytes,
            &mut sink,
            sc.child("c"),
        )
    })
    .0
    .unwrap();
    let mut staged = shared.constructed().unwrap();
    for obj in &sink.0 {
        staged.offer(obj);
    }
    assert!(staged.covers(built.root));
    drop(staged);
    let diag = shared.diagnostics().unwrap();
    assert_eq!(diag.seeded_objects, 0);
    assert_eq!(diag.seeded_bytes, 0);
    let reader = CanonicalClient::resident(Arc::clone(&shared));
    assert!(reader
        .cached_canonical_batch(&[built.root], 1024 * 1024)
        .unwrap()[0]
        .is_none());

    // Private 4 MiB validation cache failing checked_base leaves shared cache untouched.
    let private_validation = Arc::new(CanonicalCache::new(4 * 1024 * 1024));
    let validation_client = Arc::new(CanonicalClient::with_cache(
        Arc::new(FailUpstream),
        None,
        Arc::clone(&private_validation),
    ));
    let mut bad_snap = snap;
    bad_snap.effective_root = built.root;
    assert!(checked_base(validation_client, &bad_snap).is_err());
    assert_eq!(shared.diagnostics().unwrap().seeded_objects, 0);
    assert!(reader
        .cached_canonical_batch(&[built.root], 1024 * 1024)
        .unwrap()[0]
        .is_none());

    // Published admission via admit_constructed seeds the shared cache once.
    let mut published_stage = shared.constructed().unwrap();
    for obj in &sink.0 {
        published_stage.offer(obj);
    }
    shared.admit_constructed(published_stage).unwrap();
    assert!(shared.diagnostics().unwrap().seeded_objects >= 1);
    assert!(reader
        .cached_canonical_batch(&[built.root], 1024 * 1024)
        .unwrap()[0]
        .is_some());
    service.close().unwrap();
    let _ = std::fs::remove_dir_all(&fixture.directory);
}
