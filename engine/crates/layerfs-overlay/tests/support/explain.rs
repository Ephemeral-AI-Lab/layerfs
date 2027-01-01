#![allow(dead_code)]
//! Plans and programs of the indexed operation_record statements, for the
//! tests that prove they stay on the primary key and for the
//! `operation_record_profile` example.
//!
//! An open overlay holds its file under `locking_mode=EXCLUSIVE`, so the plans
//! come from a closed overlay file: the same schema, the same profile pragma
//! that changes a program (`foreign_keys`) and the same statement text. The
//! overlay keeps no `sqlite_stat*` table, so a plan does not depend on rows,
//! and the bound values change no plan.
use layerfs_overlay as sql;
use layerfs_overlay::{IndexedOperationRecordKey, IndexedOperationRecordScope};
use rusqlite::{Connection, ToSql};

/// Plans for complete-key points, a range of them, the key windows and both
/// cleanup prefixes, plus the programs of the writes, one labelled line each.
/// `closed` is the file of an overlay whose connection is closed.
pub fn plans(
    closed: &std::path::Path,
    scope: IndexedOperationRecordScope,
    key: IndexedOperationRecordKey,
    after: [u8; 32],
) -> Vec<String> {
    let connection = Connection::open(closed).unwrap();
    connection.execute_batch("PRAGMA foreign_keys=ON").unwrap();
    let stats: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'sqlite_stat%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stats, 0, "a plan would depend on the rows");
    let operation = 1_i64;
    let file = scope.file_scope.to_be_bytes();
    let kind = i64::from(key.kind);
    let point: [&dyn ToSql; 4] = [&operation, &file.as_slice(), &kind, &key.key.as_slice()];
    let keys: [&dyn ToSql; 4] = [&operation, &file.as_slice(), &kind, &after.as_slice()];
    let range: [&dyn ToSql; 5] = [point[0], point[1], point[2], point[3], point[3]];
    let operation_params: [&dyn ToSql; 1] = [&operation];
    let mut plans = Vec::new();
    for (label, statement, params) in [
        ("get", sql::INDEXED_OPERATION_RECORD_GET, point.as_slice()),
        (
            "range",
            sql::INDEXED_OPERATION_RECORD_RANGE,
            range.as_slice(),
        ),
        (
            "delete",
            sql::INDEXED_OPERATION_RECORD_DELETE,
            point.as_slice(),
        ),
        (
            "all-keys",
            sql::INDEXED_OPERATION_RECORD_ALL_KEYS,
            &keys[..3],
        ),
        (
            "keys-after",
            sql::INDEXED_OPERATION_RECORD_KEYS_AFTER,
            keys.as_slice(),
        ),
        ("entries", sql::INDEXED_OPERATION_RECORD_ENTRIES, &keys[..3]),
        (
            "entries-after",
            sql::INDEXED_OPERATION_RECORD_ENTRIES_AFTER,
            keys.as_slice(),
        ),
        (
            "operation-cleanup",
            sql::INDEXED_OPERATION_RECORD_RECLAIM_OPERATION,
            operation_params.as_slice(),
        ),
        (
            "operation-cleanup-delete",
            sql::INDEXED_OPERATION_RECORD_DELETE_OPERATION,
            point.as_slice(),
        ),
        (
            "operation-cleanup-rest",
            sql::INDEXED_OPERATION_RECORD_DELETE_REST,
            operation_params.as_slice(),
        ),
    ] {
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {statement}"))
            .unwrap();
        let rows = statement
            .query_map(params, |row| {
                Ok(format!("{label}: {}", row.get::<_, String>(3)?))
            })
            .unwrap();
        plans.extend(rows.map(Result::unwrap));
    }
    let empty: &[u8] = &[];
    let put: [&dyn ToSql; 5] = [point[0], point[1], point[2], point[3], &empty];
    for (label, statement, params) in [
        ("put-vm", sql::INDEXED_OPERATION_RECORD_PUT, put.as_slice()),
        (
            "all-keys-vm",
            sql::INDEXED_OPERATION_RECORD_ALL_KEYS,
            &keys[..3],
        ),
        (
            "keys-after-vm",
            sql::INDEXED_OPERATION_RECORD_KEYS_AFTER,
            keys.as_slice(),
        ),
        (
            "delete-vm",
            sql::INDEXED_OPERATION_RECORD_DELETE,
            point.as_slice(),
        ),
    ] {
        let mut statement = connection.prepare(&format!("EXPLAIN {statement}")).unwrap();
        let rows = statement
            .query_map(params, |row| {
                Ok(format!(
                    "{label}: {} {} {} {} {} {:?}",
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .unwrap();
        plans.extend(rows.map(Result::unwrap));
    }
    plans
}
