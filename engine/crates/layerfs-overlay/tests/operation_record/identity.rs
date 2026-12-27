//! Public full-identity operation_record, atomicity, lifetime and scoped SQL observations.
use crate::support::fixture as payload_support;
use layerfs_overlay::*;
use payload_support::Temp;

fn key(kind: u32, number: u64) -> IndexedOperationRecordKey {
    let mut key = [0; 32];
    key[24..].copy_from_slice(&number.to_be_bytes());
    IndexedOperationRecordKey { kind, key }
}
fn put(key: IndexedOperationRecordKey, value: Vec<u8>) -> IndexedOperationRecordChange {
    IndexedOperationRecordChange {
        key,
        expected: OperationRecordExpectedValue::Missing,
        value: Some(value),
    }
}
fn apply(
    db: &Overlay,
    scope: IndexedOperationRecordScope,
    changes: &[IndexedOperationRecordChange],
) {
    assert_eq!(
        db.indexed_operation_record_apply(scope, changes).unwrap(),
        IndexedOperationRecordApply::Applied
    );
}
fn scope(db: &Overlay, tag: u8, request: u64, file_scope: u64) -> IndexedOperationRecordScope {
    db.open_workspace([tag + 1; 32]).unwrap();
    IndexedOperationRecordScope {
        owner: db.acquire_operation(request).unwrap(),
        file_scope,
    }
}
fn maintain(db: &Overlay, limit: usize) {
    let mut cursor = MaintenanceCursor::default();
    for _ in 0..limit {
        let Some(step) = db.maintain(cursor).unwrap() else {
            return;
        };
        assert!(step.work.rows <= RECORD_ROWS as u64);
        assert!(step.work.data_bytes <= OPERATION_RECORD_BYTES as u64);
        cursor = step.cursor;
    }
    panic!("bounded operation_record maintenance did not finish");
}

#[test]
fn complete_keys_and_full_file_scopes_never_alias_other_custody() {
    let temp = Temp::new();
    let db = temp.db();
    let first = scope(&db, 201, 1, 0);
    let second = IndexedOperationRecordScope {
        owner: db.acquire_operation(2).unwrap(),
        file_scope: 0,
    };
    let other_file = IndexedOperationRecordScope {
        file_scope: u64::MAX,
        ..first
    };
    let low = key(u32::MAX, 1);
    let high = IndexedOperationRecordKey {
        key: [0xff; 32],
        ..low
    };
    assert!(!db.indexed_operation_record_contains(first, low).unwrap());
    assert_eq!(db.indexed_operation_record_get(first, low).unwrap(), None);
    apply(&db, first, &[put(low, vec![]), put(high, vec![11])]);
    apply(&db, second, &[put(low, vec![12])]);
    apply(&db, other_file, &[put(low, vec![13])]);
    assert!(db.indexed_operation_record_contains(first, low).unwrap());
    assert_eq!(
        db.indexed_operation_record_get(first, low).unwrap(),
        Some(vec![])
    );
    assert_eq!(
        db.indexed_operation_record_get(first, high).unwrap(),
        Some(vec![11])
    );
    for (scope, expected) in [(second, 12), (other_file, 13)] {
        assert_eq!(
            db.indexed_operation_record_get(scope, low).unwrap(),
            Some(vec![expected])
        );
    }
    let before = db.diagnostics();
    assert!(db.indexed_operation_record_contains(first, high).unwrap());
    let work = db.diagnostics().since(&before);
    assert_eq!(
        work.statements[StatementKind::OperationRecord as usize].returned_blob_bytes,
        0
    );
    let foreign_temp = Temp::new();
    let foreign = foreign_temp.db();
    assert!(matches!(
        foreign.indexed_operation_record_get(first, low),
        Err(OverlayError::Stale)
    ));
    let counts = db.resources().unwrap().counts;
    assert_eq!(
        (counts.operation_record_rows, counts.operation_record_bytes),
        (4, 3)
    );
}

#[test]
fn optional_exclusion_keeps_zero_identity_and_finds_new_lower_keys() {
    let temp = Temp::new();
    let db = temp.db();
    let scope = scope(&db, 221, 1, u64::MAX);
    let zero = key(19, 0);
    let rows: Vec<_> = (0..65).map(|n| put(key(19, n), vec![])).collect();
    apply(&db, scope, &rows);
    let before = db.diagnostics();
    let first = db.indexed_operation_record_keys(scope, 19, None).unwrap();
    let work = db.diagnostics().since(&before);
    assert_eq!(first.len(), 64);
    assert_eq!(first[0], zero.key, "None never excludes a sentinel");
    assert_eq!(first[63], key(19, 63).key);
    let operation_record = work.statements[StatementKind::OperationRecord as usize];
    assert_eq!(
        (operation_record.attempts, operation_record.executions),
        (1, 1)
    );
    assert_eq!(
        (
            operation_record.rows_returned,
            operation_record.returned_blob_bytes
        ),
        (64, 2048)
    );
    assert_eq!(operation_record.bound_bytes, 32);
    assert_eq!(operation_record.fullscan_steps, 0);
    let filtered = db
        .indexed_operation_record_keys(scope, 19, Some(zero.key))
        .unwrap();
    assert_eq!(filtered.first(), Some(&key(19, 1).key));
    assert_eq!(filtered.last(), Some(&key(19, 64).key));
    apply(
        &db,
        scope,
        &[IndexedOperationRecordChange {
            key: zero,
            expected: OperationRecordExpectedValue::ExactBytes(vec![]),
            value: None,
        }],
    );
    assert_eq!(
        db.indexed_operation_record_keys(scope, 19, None)
            .unwrap()
            .first(),
        Some(&key(19, 1).key)
    );
    apply(&db, scope, &[put(zero, vec![])]);
    assert_eq!(
        db.indexed_operation_record_keys(scope, 19, None)
            .unwrap()
            .first(),
        Some(&zero.key)
    );
    let plans = db
        .explain_indexed_operation_record(scope, zero, zero.key)
        .unwrap();
    assert!(plans
        .iter()
        .any(|p| p.starts_with("all-keys: SEARCH commit_record USING PRIMARY KEY")));
    assert!(plans.iter().any(|p| p.starts_with("all-keys-vm:")));
    println!("INDEXED_ALL_KEYS original_work={operation_record:?} plans={plans:?}");
    db.release_operation(scope.owner).unwrap();
    maintain(&db, 32);
}

#[test]
fn guarded_batches_are_atomic_capacity_bounded_and_allow_a_128_child_node_shape() {
    // Mapping-only raw drafts: two conservative 12,460-byte buffers, 128
    // reference pre/post u64 values and 258 exactly reserved descriptors.
    let mut envelope = Vec::with_capacity(258);
    envelope.push(IndexedOperationRecordChange {
        key: key(0, 0),
        expected: OperationRecordExpectedValue::ExactBytes(vec![0; 12_460]),
        value: Some(vec![1; 12_460]),
    });
    for number in 0..128 {
        envelope.push(IndexedOperationRecordChange {
            key: key(1, number),
            expected: OperationRecordExpectedValue::ExactBytes(vec![0; 8]),
            value: Some(vec![1; 8]),
        });
    }
    for number in 0..128 {
        envelope.push(put(key(2, number), vec![]));
    }
    envelope.push(put(key(3, 0), vec![]));
    let bytes = indexed_operation_record_changes_bytes(&envelope).unwrap();
    assert_eq!(
        bytes,
        24_920 + 2048 + 258 * std::mem::size_of::<IndexedOperationRecordChange>()
    );
    assert!(bytes <= OPERATION_RECORD_BYTES);
    assert_eq!(envelope.capacity(), 258);
    println!(
        "INDEXED_ENVELOPE descriptors=258 descriptor_bytes={} retained_bytes={bytes}",
        std::mem::size_of::<IndexedOperationRecordChange>()
    );
    let temp = Temp::new();
    let db = temp.db();
    let scope = scope(&db, 205, 1, 7);
    let mut changes = Vec::with_capacity(258);
    for number in 0..258 {
        changes.push(put(key(1, number), vec![1]));
    }
    assert!(indexed_operation_record_changes_bytes(&changes).unwrap() <= OPERATION_RECORD_BYTES);
    apply(&db, scope, &changes);
    let deciding = key(1, 257);
    let guarded = [
        IndexedOperationRecordChange {
            key: key(1, 0),
            expected: OperationRecordExpectedValue::ExactBytes(vec![1]),
            value: Some(vec![2, 2]),
        },
        IndexedOperationRecordChange {
            key: deciding,
            expected: OperationRecordExpectedValue::ExactBytes(vec![99]),
            value: None,
        },
    ];
    let before = db.resources().unwrap().counts;
    assert_eq!(
        db.indexed_operation_record_apply(scope, &guarded).unwrap(),
        IndexedOperationRecordApply::NotApplied {
            index: 1,
            key: deciding,
            actual: Some(vec![1]),
        }
    );
    assert_eq!(
        db.indexed_operation_record_get(scope, key(1, 0)).unwrap(),
        Some(vec![1])
    );
    assert_eq!(db.resources().unwrap().counts, before);
    apply(
        &db,
        scope,
        &[
            IndexedOperationRecordChange {
                key: key(1, 0),
                expected: OperationRecordExpectedValue::ExactBytes(vec![1]),
                value: Some(vec![2, 2]),
            },
            IndexedOperationRecordChange {
                key: deciding,
                expected: OperationRecordExpectedValue::ExactBytes(vec![1]),
                value: None,
            },
        ],
    );
    let counts = db.resources().unwrap().counts;
    assert_eq!(
        (counts.operation_record_rows, counts.operation_record_bytes),
        (257, 258)
    );
    for invalid in [
        vec![put(key(2, 0), vec![]), put(key(2, 0), vec![])],
        vec![put(key(2, 1), vec![]), put(key(2, 0), vec![])],
    ] {
        let before = db.diagnostics();
        assert!(matches!(
            db.indexed_operation_record_apply(scope, &invalid),
            Err(OverlayError::Invalid(
                "indexed operation record target order"
            ))
        ));
        assert_eq!(db.diagnostics(), before);
    }
    let mut retained = Vec::with_capacity(OPERATION_RECORD_BYTES);
    retained.push(1);
    let before = db.diagnostics();
    assert!(matches!(
        db.indexed_operation_record_apply(scope, &[put(key(3, 0), retained)]),
        Err(OverlayError::Invalid(
            "indexed operation record byte window"
        ))
    ));
    assert_eq!(db.diagnostics(), before);
}

#[test]
fn first_detached_window_finds_children_inserted_below_consumed_candidates() {
    let temp = Temp::new();
    let db = temp.db();
    let scope = scope(&db, 207, 1, 1);
    let changes: Vec<_> = (1..=80).map(|n| put(key(4, n), vec![])).collect();
    apply(&db, scope, &changes);
    let root = key(4, 1);
    let keys = db
        .indexed_operation_record_first_keys(scope, 4, root.key)
        .unwrap();
    assert_eq!(keys.len(), 64);
    assert_eq!(keys.first(), Some(&key(4, 2).key));
    assert_eq!(keys.last(), Some(&key(4, 65).key));
    apply(
        &db,
        scope,
        &[
            put(key(4, 0), vec![]),
            IndexedOperationRecordChange {
                key: key(4, 2),
                expected: OperationRecordExpectedValue::ExactBytes(vec![]),
                value: None,
            },
        ],
    );
    let keys = db
        .indexed_operation_record_first_keys(scope, 4, root.key)
        .unwrap();
    assert_eq!(keys.first(), Some(&key(4, 0).key));
    assert!(!keys.contains(&root.key));
    assert!(!keys.contains(&key(4, 2).key));
    assert!(db.indexed_operation_record_contains(scope, root).unwrap());
}

#[test]
fn state_exceeding_eight_mib_reclaims_in_windows_without_reusing_a_released_owner() {
    let temp = Temp::new();
    let db = temp.db();
    let first = scope(&db, 209, 1, 1);
    for number in 0..144 {
        apply(&db, first, &[put(key(1, number), vec![9; 60_000])]);
    }
    let before = db.resources().unwrap().counts;
    assert_eq!(before.operation_record_rows, 144);
    assert_eq!(before.operation_record_bytes, 144 * 60_000);
    assert!(before.operation_record_bytes > 8 * 1024 * 1024);
    db.release_operation(first.owner).unwrap();
    let second = IndexedOperationRecordScope {
        owner: db.acquire_operation(1).unwrap(),
        ..first
    };
    assert_ne!(first.owner, second.owner);
    apply(&db, second, &[put(key(1, 0), vec![3; 7])]);
    assert!(matches!(
        db.indexed_operation_record_get(first, key(1, 0)),
        Err(OverlayError::Stale)
    ));
    assert!(db.release_operation(first.owner).is_err());
    maintain(&db, 400);
    let after = db.resources().unwrap().counts;
    assert_eq!(
        (after.operation_record_rows, after.operation_record_bytes),
        (1, 7)
    );
    assert_eq!(
        db.indexed_operation_record_get(second, key(1, 0)).unwrap(),
        Some(vec![3; 7])
    );
    db.close().unwrap();
    assert_eq!(db.cleanup_state().unwrap(), CleanupState::Held);
    assert!(db
        .indexed_operation_record_contains(second, key(1, 0))
        .unwrap());
    assert!(matches!(
        db.indexed_operation_record_apply(second, &[put(key(2, 0), vec![])]),
        Err(OverlayError::Closed)
    ));
    db.release_operation(second.owner).unwrap();
    maintain(&db, 50);
    assert_eq!(db.cleanup_state().unwrap(), CleanupState::Queued);
    let counts = db.resources().unwrap().counts;
    assert_eq!(
        (counts.operation_record_rows, counts.operation_record_bytes),
        (0, 0)
    );
    assert_eq!(counts.namespaces, 1);
    db.close_database().unwrap();
}

#[test]
fn an_ended_operation_goes_in_pages_and_its_last_page_ends_the_cleanup() {
    let temp = Temp::new();
    let db = temp.db();
    let many = scope(&db, 120, 1, 7);
    let wide = IndexedOperationRecordScope {
        owner: db.acquire_operation(2).unwrap(),
        ..many
    };
    let other = IndexedOperationRecordScope {
        owner: db.acquire_operation(3).unwrap(),
        ..many
    };
    for number in 0..65 {
        apply(&db, many, &[put(key(1, number), vec![1; 9])]);
    }
    for number in 0..3 {
        apply(&db, wide, &[put(key(1, number), vec![2; 30_000])]);
    }
    apply(&db, other, &[put(key(1, 0), vec![3; 5])]);
    let steps = || {
        let mut steps = Vec::new();
        let mut cursor = MaintenanceCursor::default();
        while let Some(step) = db.maintain(cursor).unwrap() {
            cursor = step.cursor;
            steps.push((step.work.rows, step.work.data_bytes, step.work.done));
        }
        steps
    };
    // As many records as a page holds, then the one that is left.
    db.release_operation(many.owner).unwrap();
    assert_eq!(steps(), [(64, 64 * 9, false), (1, 9, true)]);
    // As many as its bytes hold.
    db.release_operation(wide.owner).unwrap();
    assert_eq!(steps(), [(2, 60_000, false), (1, 30_000, true)]);
    let counts = db.resources().unwrap().counts;
    assert_eq!(
        (counts.operation_record_rows, counts.operation_record_bytes),
        (1, 5)
    );
    // An operation without records leaves only its item.
    let empty = db.acquire_operation(4).unwrap();
    db.release_operation(empty).unwrap();
    assert_eq!(steps().len(), 1);
    db.release_operation(other.owner).unwrap();
    assert_eq!(steps(), [(1, 5, true)]);
    // What the first page leaves goes at once if no other operation has a
    // record, and else in pages.
    let alone = IndexedOperationRecordScope {
        owner: db.acquire_operation(5).unwrap(),
        ..many
    };
    let record = |number| put(key(1, number), vec![4; 9]);
    let page: Vec<_> = (0..64).map(record).collect();
    for start in [0, 64, 128] {
        let moved: Vec<_> = (start..start + 64).map(record).collect();
        apply(&db, alone, &moved);
    }
    db.release_operation(alone.owner).unwrap();
    assert_eq!(steps(), [(64, 64 * 9, false), (128, 0, true)]);
    let (first, second) = (
        db.acquire_operation(6).unwrap(),
        db.acquire_operation(7).unwrap(),
    );
    let beside = |owner| IndexedOperationRecordScope { owner, ..many };
    apply(&db, beside(first), &page);
    apply(&db, beside(first), &[record(64)]);
    apply(&db, beside(second), &[record(0)]);
    db.release_operation(first).unwrap();
    assert_eq!(steps(), [(64, 64 * 9, false), (1, 9, true)]);
    let counts = db.resources().unwrap().counts;
    assert_eq!(counts.operation_record_rows, 1);
}
