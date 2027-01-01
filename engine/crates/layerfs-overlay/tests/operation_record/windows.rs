//! Windows of records: neighbours are read, checked and written together, and
//! every answer and every refusal is that of one key at a time.
use crate::support::fixture as payload_support;
use layerfs_overlay::*;
use payload_support::{explain_indexed_operation_record, Temp};
use std::collections::BTreeMap;

fn key(kind: u32, number: u64) -> IndexedOperationRecordKey {
    let mut key = [0; 32];
    key[24..].copy_from_slice(&number.to_be_bytes());
    IndexedOperationRecordKey { kind, key }
}
fn change(
    key: IndexedOperationRecordKey,
    old: Option<&[u8]>,
    new: Option<&[u8]>,
) -> IndexedOperationRecordChange {
    IndexedOperationRecordChange {
        key,
        expected: old.map_or(OperationRecordExpectedValue::Missing, |old| {
            OperationRecordExpectedValue::ExactBytes(old.to_vec())
        }),
        value: new.map(<[u8]>::to_vec),
    }
}
fn scope(db: &Overlay) -> IndexedOperationRecordScope {
    db.open_workspace([9; 32]).unwrap();
    IndexedOperationRecordScope {
        owner: db.acquire_operation(1).unwrap(),
        file_scope: 0,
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
/// The answer of one job, its record statements and its transactions.
fn counted<T>(db: &Overlay, job: impl FnOnce() -> T) -> (T, StatementWork, u64) {
    let before = db.diagnostics();
    let answer = job();
    let work = db.diagnostics().since(&before).statements;
    (
        answer,
        work[StatementKind::OperationRecord as usize],
        work[StatementKind::Commit as usize].executions,
    )
}

#[test]
fn many_keys_are_answered_in_the_order_asked_and_neighbours_by_one_statement() {
    let temp = Temp::new();
    let db = temp.db();
    let scope = scope(&db);
    // Kind 5 has every number but 40, kind 6 every fourth, kind 7 none. An
    // empty value is a record.
    let mut model = BTreeMap::new();
    for number in (0..80).filter(|number| *number != 40) {
        model.insert(key(5, number), vec![5; number as usize % 3]);
    }
    for number in (0..80).step_by(4) {
        model.insert(key(6, number), vec![6, number as u8]);
    }
    for (key, value) in &model {
        apply(&db, scope, &[change(*key, None, Some(value))]);
    }
    let answers = |asked: &[IndexedOperationRecordKey]| -> Vec<Option<Vec<u8>>> {
        asked.iter().map(|key| model.get(key).cloned()).collect()
    };
    // The last serial first, its kinds in turn, and one key twice.
    let mut asked: Vec<_> = (30..51)
        .rev()
        .flat_map(|number| [7, 5, 6].map(|kind| key(kind, number)))
        .collect();
    asked.push(asked[4]);
    assert_eq!(asked.len(), RECORD_ROWS);
    let (values, sql, transactions) = counted(&db, || {
        db.indexed_operation_record_get_many(scope, &asked).unwrap()
    });
    assert_eq!(values, answers(&asked));
    assert_eq!((sql.executions, sql.rows_returned), (3, 20 + 5));
    assert_eq!((sql.rows_changed, transactions), (0, 0));

    // A step of four is still a neighbour. A wider one, another kind and a
    // different leading part begin another read; no row between is an answer.
    let asked = [1, 5, 6, 11, 60, 255, 256, u64::MAX].map(|number| key(5, number));
    let (values, sql, _) = counted(&db, || {
        db.indexed_operation_record_get_many(scope, &asked).unwrap()
    });
    assert_eq!(values, answers(&asked));
    assert_eq!((sql.executions, sql.rows_returned), (6, 6 + 1 + 1));
    assert!(db
        .indexed_operation_record_get_many(scope, &[])
        .unwrap()
        .is_empty());

    let plans = explain_indexed_operation_record(scope, key(5, 1), key(5, 1).key);
    assert!(plans.iter().any(|plan| plan.starts_with("range: SEARCH")
        && plan.contains("USING PRIMARY KEY")
        && plan.contains("key>? AND key<?")));
    assert!(!plans.iter().any(|plan| plan.contains("USE TEMP B-TREE")));
}

#[test]
fn many_values_fit_one_envelope_or_none_is_answered() {
    let temp = Temp::new();
    let db = temp.db();
    let scope = scope(&db);
    let half = vec![1; OPERATION_RECORD_BYTES / 2];
    for (number, value) in [(1, &half[..]), (2, &half), (3, &[1])] {
        apply(&db, scope, &[change(key(5, number), None, Some(value))]);
    }
    let read = |asked: &[u64]| {
        let asked: Vec<_> = asked.iter().map(|number| key(5, *number)).collect();
        db.indexed_operation_record_get_many(scope, &asked)
    };
    assert_eq!(
        read(&[2, 1]).unwrap(),
        [Some(half.clone()), Some(half.clone())]
    );
    for asked in [&[1, 2, 3][..], &[1, 1, 1], &[3, 2, 1]] {
        assert!(matches!(
            read(asked),
            Err(OverlayError::Invalid("indexed operation_record values"))
        ));
    }
    assert!(matches!(
        read(&[1; RECORD_ROWS + 1]),
        Err(OverlayError::Invalid("indexed operation_record key list"))
    ));
}

#[test]
fn a_window_is_checked_by_kind_and_written_seven_records_at_a_time() {
    let temp = Temp::new();
    let db = temp.db();
    let scope = scope(&db);
    let window = |change: &dyn Fn(u32, u64) -> IndexedOperationRecordChange| {
        let mut changes = Vec::new();
        for kind in 4..7 {
            changes.extend((1..22).map(|number| change(kind, number)));
        }
        changes
    };
    let read = |kind| {
        let asked: Vec<_> = (1..22).map(|number| key(kind, number)).collect();
        db.indexed_operation_record_get_many(scope, &asked).unwrap()
    };
    // The records of 21 new serials: one check of each kind, nine writes.
    let new = window(&|kind, number| change(key(kind, number), None, Some(&[number as u8])));
    let ((), sql, transactions) = counted(&db, || apply(&db, scope, &new));
    assert_eq!((sql.executions, sql.rows_changed), (3 + 9, 63));
    assert_eq!((sql.rows_returned, transactions), (0, 1));

    // A record that keeps its bytes is only checked.
    let next = window(&|kind, number| {
        let old = [number as u8];
        let row = [old[0], 0xff];
        change(
            key(kind, number),
            Some(&old),
            Some(if kind == 5 { &row } else { &old }),
        )
    });
    let ((), sql, transactions) = counted(&db, || apply(&db, scope, &next));
    assert_eq!((sql.executions, sql.rows_changed), (3 + 3, 21));
    assert_eq!((sql.rows_returned, transactions), (63, 1));
    for (index, value) in read(5).into_iter().enumerate() {
        assert_eq!(value, Some(vec![index as u8 + 1, 0xff]));
    }
    let ((), sql, transactions) = counted(&db, || apply(&db, scope, &next[..21]));
    assert_eq!((sql.executions, sql.rows_changed), (1, 0));
    assert_eq!(transactions, 0, "a batch of guards writes nothing");

    // Deletions, and writes that fill no group of seven.
    let mut last: Vec<_> = (1..22)
        .map(|number| change(key(4, number), Some(&[number as u8]), None))
        .collect();
    last.extend((30..40).map(|number| change(key(4, number), None, Some(&[]))));
    last.push(change(key(5, 50), None, None));
    let ((), sql, transactions) = counted(&db, || apply(&db, scope, &last));
    // Three runs to check: numbers 21 and 30 are no neighbours.
    assert_eq!(sql.executions, 3 + 21 + 1 + 3);
    assert_eq!((sql.rows_changed, transactions), (31, 1));
    assert!(read(4).iter().all(Option::is_none));
    let counts = db.resources().unwrap().counts;
    assert_eq!(counts.operation_record_rows, 63 - 21 + 10);
}

#[test]
fn the_first_guard_that_fails_is_reported_and_no_change_of_the_batch_stays() {
    let temp = Temp::new();
    let db = temp.db();
    let scope = scope(&db);
    // Numbers 2, 4, 6, ... of kind 5 and number 1 of kind 6.
    for number in (2..20).step_by(2) {
        apply(
            &db,
            scope,
            &[change(key(5, number), None, Some(&[number as u8]))],
        );
    }
    apply(&db, scope, &[change(key(6, 1), None, Some(&[]))]);
    let right = |number: u64| {
        let old = [number as u8];
        let old = (number % 2 == 0).then_some(&old[..]);
        change(key(5, number), old, Some(b"new"))
    };
    let stored = |db: &Overlay| {
        let asked: Vec<_> = (0..24).map(|number| key(5, number)).collect();
        db.indexed_operation_record_get_many(scope, &asked).unwrap()
    };
    let before = stored(&db);
    // Each place of the run, and a run of its own; also a later failure too.
    for wrong in [2, 3, 10, 11, 18, 19] {
        for (old, actual) in [
            (None, (wrong % 2 == 0).then(|| vec![wrong as u8])),
            (
                Some(&b"other"[..]),
                (wrong % 2 == 0).then(|| vec![wrong as u8]),
            ),
        ] {
            if old.is_none() && actual.is_none() {
                continue;
            }
            let mut batch: Vec<_> = (2..20).map(right).collect();
            let index = wrong as usize - 2;
            batch[index] = change(key(5, wrong), old, None);
            batch.push(change(key(6, 1), None, Some(&[1])));
            let (answer, sql, transactions) = counted(&db, || {
                db.indexed_operation_record_apply(scope, &batch).unwrap()
            });
            assert_eq!(
                answer,
                IndexedOperationRecordApply::NotApplied {
                    index,
                    key: key(5, wrong),
                    actual,
                }
            );
            assert_eq!((sql.rows_changed, transactions), (0, 0));
        }
    }
    // The failure of the last run is found with all runs before it right.
    let mut batch: Vec<_> = (2..20).map(right).collect();
    batch.push(change(key(6, 1), None, Some(&[1])));
    assert_eq!(
        db.indexed_operation_record_apply(scope, &batch).unwrap(),
        IndexedOperationRecordApply::NotApplied {
            index: 18,
            key: key(6, 1),
            actual: Some(vec![]),
        }
    );
    assert_eq!(stored(&db), before);
    batch.pop();
    apply(&db, scope, &batch);
    assert_eq!(stored(&db)[2..20], vec![Some(b"new".to_vec()); 18]);
}
