//! Exact strategy/program diagnostics; execution and residency remain separate.
use crate::{
    db::integer, sql, IndexedOperationRecordKey, IndexedOperationRecordScope, Overlay,
    OverlayResult, StatementKind,
};

impl Overlay {
    /// Plans for complete-key points, a range of them, the one-root exclusion
    /// and both cleanup prefixes, plus the programs of the writes.
    /// Human-readable output is an operator diagnostic, not a parsed contract.
    pub fn explain_indexed_operation_record(
        &self,
        scope: IndexedOperationRecordScope,
        key: IndexedOperationRecordKey,
        excluded_root: [u8; 32],
    ) -> OverlayResult<Vec<String>> {
        self.check_operation(scope.owner)?;
        let operation = integer(scope.owner.owner)?;
        let file = scope.file_scope.to_be_bytes();
        let kind = i64::from(key.kind);
        let point: [&dyn rusqlite::ToSql; 4] =
            [&operation, &file.as_slice(), &kind, &key.key.as_slice()];
        let keys: [&dyn rusqlite::ToSql; 4] = [
            &operation,
            &file.as_slice(),
            &kind,
            &excluded_root.as_slice(),
        ];
        let range: [&dyn rusqlite::ToSql; 5] = [point[0], point[1], point[2], point[3], point[3]];
        let operation_params: [&dyn rusqlite::ToSql; 1] = [&operation];
        let mut plans = Vec::new();
        for (label, statement, params, bytes) in [
            (
                "contains",
                sql::INDEXED_OPERATION_RECORD_CONTAINS,
                point.as_slice(),
                64,
            ),
            (
                "get",
                sql::INDEXED_OPERATION_RECORD_GET,
                point.as_slice(),
                64,
            ),
            (
                "range",
                sql::INDEXED_OPERATION_RECORD_RANGE,
                range.as_slice(),
                96,
            ),
            (
                "delete",
                sql::INDEXED_OPERATION_RECORD_DELETE,
                point.as_slice(),
                64,
            ),
            (
                "keys",
                sql::INDEXED_OPERATION_RECORD_KEYS,
                keys.as_slice(),
                64,
            ),
            (
                "all-keys",
                sql::INDEXED_OPERATION_RECORD_ALL_KEYS,
                &keys[..3],
                32,
            ),
            (
                "keys-after",
                sql::INDEXED_OPERATION_RECORD_KEYS_AFTER,
                keys.as_slice(),
                64,
            ),
            (
                "entries",
                sql::INDEXED_OPERATION_RECORD_ENTRIES,
                &keys[..3],
                32,
            ),
            (
                "entries-after",
                sql::INDEXED_OPERATION_RECORD_ENTRIES_AFTER,
                keys.as_slice(),
                64,
            ),
            (
                "operation-cleanup",
                sql::INDEXED_OPERATION_RECORD_RECLAIM_OPERATION,
                operation_params.as_slice(),
                16,
            ),
            (
                "operation-cleanup-delete",
                sql::INDEXED_OPERATION_RECORD_DELETE_OPERATION,
                point.as_slice(),
                64,
            ),
            (
                "operation-cleanup-rest",
                sql::INDEXED_OPERATION_RECORD_DELETE_REST,
                operation_params.as_slice(),
                16,
            ),
        ] {
            plans.extend(self.query(
                StatementKind::Explain,
                &format!("EXPLAIN QUERY PLAN {statement}"),
                params,
                bytes,
                |row| Ok(format!("{label}: {}", row.get::<_, String>(3)?)),
            )?);
        }
        let empty: &[u8] = &[];
        let put: [&dyn rusqlite::ToSql; 5] = [point[0], point[1], point[2], point[3], &empty];
        for (label, statement, params, bytes) in [
            (
                "put-vm",
                sql::INDEXED_OPERATION_RECORD_PUT,
                put.as_slice(),
                64,
            ),
            (
                "keys-vm",
                sql::INDEXED_OPERATION_RECORD_KEYS,
                keys.as_slice(),
                64,
            ),
            (
                "all-keys-vm",
                sql::INDEXED_OPERATION_RECORD_ALL_KEYS,
                &keys[..3],
                32,
            ),
            (
                "keys-after-vm",
                sql::INDEXED_OPERATION_RECORD_KEYS_AFTER,
                keys.as_slice(),
                64,
            ),
            (
                "delete-vm",
                sql::INDEXED_OPERATION_RECORD_DELETE,
                point.as_slice(),
                64,
            ),
        ] {
            plans.extend(self.query(
                StatementKind::Explain,
                &format!("EXPLAIN {statement}"),
                params,
                bytes,
                |row| {
                    Ok(format!(
                        "{label}: {} {} {} {} {} {:?}",
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                },
            )?);
        }
        Ok(plans)
    }
}
