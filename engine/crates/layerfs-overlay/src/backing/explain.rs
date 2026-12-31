//! Exact strategy/program diagnostics; execution and residency remain separate.
use crate::{
    db::integer, sql, IndexedOperationRecordKey, IndexedOperationRecordScope, Overlay,
    OverlayResult, StatementKind,
};

impl Overlay {
    /// Plans for complete-key points, a range of them, the key
    /// windows and both cleanup prefixes, plus the programs of the writes.
    /// Human-readable output is an operator diagnostic, not a parsed contract.
    pub fn explain_indexed_operation_record(
        &self,
        scope: IndexedOperationRecordScope,
        key: IndexedOperationRecordKey,
        after: [u8; 32],
    ) -> OverlayResult<Vec<String>> {
        self.check_operation(scope.owner)?;
        let operation = integer(scope.owner.owner)?;
        let file = scope.file_scope.to_be_bytes();
        let kind = i64::from(key.kind);
        let point: &[&dyn rusqlite::ToSql] =
            &[&operation, &file.as_slice(), &kind, &key.key.as_slice()];
        let keys: &[&dyn rusqlite::ToSql] =
            &[&operation, &file.as_slice(), &kind, &after.as_slice()];
        let range: &[&dyn rusqlite::ToSql] = &[point[0], point[1], point[2], point[3], point[3]];
        // Plans and VM programs must describe identical statements and binds.
        let delete = (sql::INDEXED_OPERATION_RECORD_DELETE, point, 64);
        let all_keys = (sql::INDEXED_OPERATION_RECORD_ALL_KEYS, &keys[..3], 32);
        let keys_after = (sql::INDEXED_OPERATION_RECORD_KEYS_AFTER, keys, 64);
        let cleanup = (
            sql::INDEXED_OPERATION_RECORD_RECLAIM_OPERATION,
            &point[..1],
            16,
        );
        let cleanup_delete = (sql::INDEXED_OPERATION_RECORD_DELETE_OPERATION, point, 64);
        let cleanup_rest = (sql::INDEXED_OPERATION_RECORD_DELETE_REST, &point[..1], 16);
        let mut plans = Vec::new();
        for (label, (statement, params, bytes)) in [
            ("get", (sql::INDEXED_OPERATION_RECORD_GET, point, 64)),
            ("range", (sql::INDEXED_OPERATION_RECORD_RANGE, range, 96)),
            ("delete", delete),
            ("all-keys", all_keys),
            ("keys-after", keys_after),
            (
                "entries",
                (sql::INDEXED_OPERATION_RECORD_ENTRIES, &keys[..3], 32),
            ),
            (
                "entries-after",
                (sql::INDEXED_OPERATION_RECORD_ENTRIES_AFTER, keys, 64),
            ),
            ("operation-cleanup", cleanup),
            ("operation-cleanup-delete", cleanup_delete),
            ("operation-cleanup-rest", cleanup_rest),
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
        for (label, (statement, params, bytes)) in [
            (
                "put-vm",
                (sql::INDEXED_OPERATION_RECORD_PUT, put.as_slice(), 64),
            ),
            ("all-keys-vm", all_keys),
            ("keys-after-vm", keys_after),
            ("delete-vm", delete),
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
