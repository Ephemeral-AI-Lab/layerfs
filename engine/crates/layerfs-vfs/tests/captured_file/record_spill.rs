//! The edit record cache past its budget over real Workspace operation records:
//! the spilled edit has the memory route's root and bytes, and a spill the
//! overlay refuses stays in the records' custody.
use crate::captured_support::*;
use crate::common;
use layerfs_content::{
    apply_edits_backed, CachedEditBacking, ConstructedFile, ConstructionPolicy, ContentError,
    ContentResult, Edit, EditRecordKey, EditRequest, IndexedEditBacking, ObjectId,
};
use layerfs_overlay::{
    IndexedOperationRecordApply, IndexedOperationRecordChange, IndexedOperationRecordKey,
    IndexedOperationRecordScope, OperationRecordExpectedValue,
};
use layerfs_store_service::OwnerClient;
use layerfs_telemetry::timer::Timing;
use layerfs_vfs::{
    IndexedEditRecords, OperationRecordApply, OperationRecordRefusal, OperationRecordReply,
    OverlayOperationRecords, WorkspaceError, WorkspaceResult,
};
use std::cell::{Cell, RefCell};

const BLOCK: usize = 4096;
/// Far below what the edit's draft records take.
const BUDGET: usize = 4 * 1024;
/// The editor's scope marker kind.
const SCOPE: u32 = 10;

/// An 8 MiB base with scattered rewrites, and the store's root of that base.
fn edited(case: &Case, base: Vec<u8>) -> Model {
    let root = common::file(&case.store, &base);
    let mut bytes = base;
    let mut edits = Vec::new();
    for index in 0..48 {
        let at = 11 * BLOCK + index * 41 * BLOCK;
        bytes[at..at + BLOCK].copy_from_slice(&[index as u8; BLOCK]);
        edits.push(Edit::overwrite(at as u64, (at + BLOCK) as u64));
    }
    Model {
        root,
        base: bytes.len() as u64,
        bytes,
        edits,
    }
}
fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut bytes = Vec::with_capacity(length + 8);
    while bytes.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(length);
    bytes
}
fn apply(
    case: &Case,
    model: &Model,
    backing: &mut dyn IndexedEditBacking,
) -> ContentResult<ConstructedFile> {
    let policy = ConstructionPolicy::frozen_default();
    Timing::disabled("record-spill", |scope| {
        apply_edits_backed(
            policy,
            &policy.capacities(),
            &case.store,
            EditRequest {
                root: model.root,
                edits: model,
                source: model,
            },
            &mut case.store.clone(),
            backing,
            scope.child("construct"),
        )
    })
    .0
}
fn record_scope(case: &Case) -> IndexedOperationRecordScope {
    let owner = case.job(|client, route| client.acquire_operation(route, case.request()));
    IndexedOperationRecordScope {
        owner,
        file_scope: 93,
    }
}

/// The real records, but another writer takes the first spilled batch's first
/// key just before that batch arrives.
struct Contended<'a> {
    client: &'a OwnerClient,
    calls: Cell<u64>,
    batch: RefCell<Vec<IndexedOperationRecordKey>>,
}
impl OverlayOperationRecords for Contended<'_> {
    fn operation_record_contains(
        &self,
        scope: IndexedOperationRecordScope,
        key: IndexedOperationRecordKey,
    ) -> WorkspaceResult<OperationRecordReply<bool>> {
        self.calls.set(self.calls.get() + 1);
        self.client.operation_record_contains(scope, key)
    }
    fn operation_record_get(
        &self,
        scope: IndexedOperationRecordScope,
        key: IndexedOperationRecordKey,
    ) -> WorkspaceResult<OperationRecordReply<Option<Vec<u8>>>> {
        self.calls.set(self.calls.get() + 1);
        self.client.operation_record_get(scope, key)
    }
    fn operation_record_apply(
        &self,
        scope: IndexedOperationRecordScope,
        changes: Vec<IndexedOperationRecordChange>,
    ) -> WorkspaceResult<OperationRecordReply<OperationRecordApply>> {
        self.calls.set(self.calls.get() + 1);
        if self.batch.borrow().is_empty() && changes.iter().all(|change| change.key.kind != SCOPE) {
            *self.batch.borrow_mut() = changes.iter().map(|change| change.key).collect();
            self.client.operation_record_apply(
                scope,
                vec![IndexedOperationRecordChange {
                    key: changes[0].key,
                    expected: OperationRecordExpectedValue::Missing,
                    value: Some(b"another writer".to_vec()),
                }],
            )?;
        }
        self.client.operation_record_apply(scope, changes)
    }
    fn operation_record_keys(
        &self,
        scope: IndexedOperationRecordScope,
        kind: u32,
        excluded: Option<[u8; 32]>,
    ) -> WorkspaceResult<OperationRecordReply<Vec<[u8; 32]>>> {
        self.calls.set(self.calls.get() + 1);
        self.client.operation_record_keys(scope, kind, excluded)
    }
}

#[test]
fn a_spilled_edit_over_workspace_records_has_the_memory_route_root_and_bytes() {
    let base = noise(8 * 1024 * 1024);
    let case = Case::over(common::fixture_with(base.clone()));
    let model = edited(&case, base);
    let scope = record_scope(&case);
    let mut records = IndexedEditRecords::new(&case.client, scope);
    let (root, work): (ObjectId, _) = {
        let mut cache = CachedEditBacking::new(&mut records, BUDGET);
        let root = apply(&case, &model, &mut cache).unwrap().root;
        (root, cache.work())
    };
    // Records left the cache for the overlay and were read back from it.
    assert!(work.written_batches > 0, "{work:?}");
    assert!(work.written_changes > 0 && work.loads > 0, "{work:?}");
    let custody = records.into_custody();
    assert!(custody.failure.is_none(), "{:?}", custody.failure);
    assert!(custody.work.calls > work.written_batches);
    case.oracle(root, &model.bytes, Some(&model));
    drop(custody);
    release_operation(&case, scope.owner);
}

#[test]
fn a_refused_spill_over_workspace_records_keeps_its_custody() {
    let base = noise(8 * 1024 * 1024);
    let case = Case::over(common::fixture_with(base.clone()));
    let model = edited(&case, base);
    let scope = record_scope(&case);
    let contended = Contended {
        client: &case.client,
        calls: Cell::new(0),
        batch: RefCell::new(Vec::new()),
    };
    let mut records = IndexedEditRecords::new(&contended, scope);
    {
        let mut cache = CachedEditBacking::new(&mut records, BUDGET);
        assert_eq!(
            apply(&case, &model, &mut cache).unwrap_err(),
            ContentError::ProviderFailure {
                what: "edit record cache precondition"
            }
        );
        let calls = contended.calls.get();
        assert_eq!(
            cache.get(EditRecordKey {
                kind: 1,
                key: [0; 32]
            }),
            Err(ContentError::ProviderFailure {
                what: "edit record cache terminal"
            })
        );
        assert_eq!(contended.calls.get(), calls, "no job after the refusal");
    }
    // The overlay's own refusal is the records' first failure.
    let custody = records.into_custody();
    let batch = contended.batch.into_inner();
    assert_eq!(custody.scope, scope);
    let Some(WorkspaceError::Service(cause)) = &custody.failure else {
        panic!("{custody:?}");
    };
    let refusal = cause.downcast_ref::<OperationRecordRefusal>().unwrap();
    assert!(
        matches!(&refusal.0, IndexedOperationRecordApply::NotApplied { key, .. } if *key == batch[0]),
        "{refusal}"
    );
    // The guard held: the other writer's record stands and none of the
    // refused batch was applied.
    assert!(batch.len() > 1, "{batch:?}");
    let held = |key| case.client.operation_record_get(scope, key).unwrap().value;
    assert_eq!(held(batch[0]).as_deref(), Some(&b"another writer"[..]));
    for key in &batch[1..] {
        assert_eq!(held(*key), None);
    }
    drop(custody);
    release_operation(&case, scope.owner);
}
