//! Short guarded full-key operation_record jobs in the existing operation namespace.
use crate::{
    db::integer, indexed_operation_record_changes_bytes, sql, IndexedOperationRecordApply,
    IndexedOperationRecordChange, IndexedOperationRecordKey, IndexedOperationRecordScope,
    OperationRecordExpectedValue, Overlay, OverlayError, OverlayResult, StatementKind,
    OPERATION_RECORD_BYTES, RECORD_ROWS,
};

/// Key-ordered (key, value) rows and whether the kind ends after them.
type Window = (Vec<([u8; 32], Vec<u8>)>, bool);

/// The value a change expects its record to have.
fn expected(change: &IndexedOperationRecordChange) -> Option<&[u8]> {
    match &change.expected {
        OperationRecordExpectedValue::Missing => None,
        OperationRecordExpectedValue::ExactBytes(bytes) => Some(bytes),
    }
}
/// Whether two keys in order are so near each other that reading what lies
/// between them costs less than a second search.
fn near(a: &IndexedOperationRecordKey, b: &IndexedOperationRecordKey) -> bool {
    let ([a_head @ .., a_last], [b_head @ .., b_last]) = (&a.key, &b.key);
    a.kind == b.kind && a_head == b_head && b_last - a_last <= 4
}

impl Overlay {
    /// Membership projects no value BLOB. Existing owner custody stays readable
    /// after logical close; a released or foreign owner is refused.
    pub fn indexed_operation_record_contains(
        &self,
        scope: IndexedOperationRecordScope,
        key: IndexedOperationRecordKey,
    ) -> OverlayResult<bool> {
        self.fence_operation(scope.owner, false)?;
        let file = scope.file_scope.to_be_bytes();
        Ok(!self
            .query(
                StatementKind::OperationRecord,
                sql::INDEXED_OPERATION_RECORD_CONTAINS,
                &[
                    &integer(scope.owner.owner)?,
                    &file.as_slice(),
                    &i64::from(key.kind),
                    &key.key.as_slice(),
                ],
                64,
                |_| Ok(()),
            )?
            .is_empty())
    }

    /// Reads at most one bounded raw value without Content interpretation.
    pub fn indexed_operation_record_get(
        &self,
        scope: IndexedOperationRecordScope,
        key: IndexedOperationRecordKey,
    ) -> OverlayResult<Option<Vec<u8>>> {
        self.fence_operation(scope.owner, false)?;
        self.indexed_value(scope, key)
    }

    /// Reads the bounded raw values of at most `RECORD_ROWS` keys under one
    /// fence, in the order asked. Together they stay inside one record envelope.
    pub fn indexed_operation_record_get_many(
        &self,
        scope: IndexedOperationRecordScope,
        keys: &[IndexedOperationRecordKey],
    ) -> OverlayResult<Vec<Option<Vec<u8>>>> {
        if keys.len() > RECORD_ROWS {
            return Err(OverlayError::Invalid("indexed operation_record key list"));
        }
        self.fence_operation(scope.owner, false)?;
        let mut wanted: Vec<_> = keys.iter().copied().zip(0_usize..).collect();
        wanted.sort_unstable();
        let mut values = vec![None; keys.len()];
        let mut bytes = 0_usize;
        self.indexed_values(
            scope,
            &wanted,
            |(key, _)| *key,
            |(_, index), value| {
                bytes = bytes.saturating_add(value.map_or(0, <[u8]>::len));
                if bytes <= OPERATION_RECORD_BYTES {
                    values[*index] = value.map(<[u8]>::to_vec);
                }
            },
        )?;
        if bytes > OPERATION_RECORD_BYTES {
            return Err(OverlayError::Invalid("indexed operation_record values"));
        }
        Ok(values)
    }

    /// Gives every item its raw value, in the order of the items, which are
    /// sorted by key. A construction works on neighbours: keys near each other
    /// are read as one range, any other key by itself.
    fn indexed_values<T>(
        &self,
        scope: IndexedOperationRecordScope,
        items: &[T],
        key: impl Fn(&T) -> IndexedOperationRecordKey,
        mut give: impl FnMut(&T, Option<&[u8]>),
    ) -> OverlayResult<()> {
        let operation = integer(scope.owner.owner)?;
        let file = scope.file_scope.to_be_bytes();
        for run in items.chunk_by(|a, b| near(&key(a), &key(b))) {
            let (first, last) = (key(&run[0]), key(&run[run.len() - 1]));
            let single = run.len() == 1;
            let params: [&dyn rusqlite::ToSql; 5] = [
                &operation,
                &file.as_slice(),
                &i64::from(first.kind),
                &first.key.as_slice(),
                &last.key.as_slice(),
            ];
            let (sql, params, bytes) = if single {
                (sql::INDEXED_OPERATION_RECORD_GET, &params[..4], 64)
            } else {
                (sql::INDEXED_OPERATION_RECORD_RANGE, &params[..], 96)
            };
            let mut left = run.iter().peekable();
            self.query(StatementKind::OperationRecord, sql, params, bytes, |r| {
                let value = r.get_ref(0)?.as_blob()?;
                let found = match single {
                    true => first.key.as_slice(),
                    false => r.get_ref(1)?.as_blob()?,
                };
                while let Some(item) = left.next_if(|item| key(item).key[..] <= *found) {
                    give(item, (key(item).key[..] == *found).then_some(value));
                }
                Ok(())
            })?;
            left.for_each(|item| give(item, None));
        }
        Ok(())
    }

    fn indexed_value(
        &self,
        scope: IndexedOperationRecordScope,
        key: IndexedOperationRecordKey,
    ) -> OverlayResult<Option<Vec<u8>>> {
        let file = scope.file_scope.to_be_bytes();
        self.query(
            StatementKind::OperationRecord,
            sql::INDEXED_OPERATION_RECORD_GET,
            &[
                &integer(scope.owner.owner)?,
                &file.as_slice(),
                &i64::from(key.kind),
                &key.key.as_slice(),
            ],
            64,
            |r| r.get(0),
        )
        .map(|mut rows| rows.pop())
    }

    /// One attempt: every exact precondition is checked before any row change.
    /// The capacity bound applies to this job, never to total edit state. Values
    /// larger than this raw-record protocol need an explicit sharded provider.
    pub fn indexed_operation_record_apply(
        &self,
        scope: IndexedOperationRecordScope,
        changes: &[IndexedOperationRecordChange],
    ) -> OverlayResult<IndexedOperationRecordApply> {
        indexed_operation_record_changes_bytes(changes)?;
        self.atomic(|| {
            self.fence_operation(scope.owner, true)?;
            let mut index = 0;
            let mut refused = None;
            self.indexed_values(
                scope,
                changes,
                |change| change.key,
                |change, actual| {
                    if refused.is_none() && actual != expected(change) {
                        refused = Some(IndexedOperationRecordApply::NotApplied {
                            index,
                            key: change.key,
                            actual: actual.map(<[u8]>::to_vec),
                        });
                    }
                    index += 1;
                },
            )?;
            if let Some(refused) = refused {
                return Ok(refused);
            }
            self.indexed_writes(scope, changes)?;
            Ok(IndexedOperationRecordApply::Applied)
        })
    }

    /// Writes changes whose preconditions hold.
    fn indexed_writes(
        &self,
        scope: IndexedOperationRecordScope,
        changes: &[IndexedOperationRecordChange],
    ) -> OverlayResult<()> {
        let operation = integer(scope.owner.owner)?;
        let file = scope.file_scope.to_be_bytes();
        let file = file.as_slice();
        let mut puts = Vec::with_capacity(changes.len());
        for change in changes {
            let (kind, key) = (i64::from(change.key.kind), change.key.key.as_slice());
            match change.value.as_deref() {
                // The record is so already: the change was only a guard.
                value if value == expected(change) => {}
                Some(value) => puts.push((kind, key, value)),
                None => {
                    self.execute(
                        StatementKind::OperationRecord,
                        sql::INDEXED_OPERATION_RECORD_DELETE,
                        &[&operation, &file, &kind, &key],
                        64,
                    )?;
                }
            }
        }
        for group in puts.chunks(sql::INDEXED_OPERATION_RECORD_PUTS) {
            let (sql, rows) = if group.len() == sql::INDEXED_OPERATION_RECORD_PUTS {
                (sql::INDEXED_OPERATION_RECORD_PUT_MANY, group.len())
            } else {
                (sql::INDEXED_OPERATION_RECORD_PUT, 1)
            };
            for rows in group.chunks(rows) {
                let mut params: Vec<&dyn rusqlite::ToSql> = vec![&operation, &file];
                let mut bytes = 16;
                for (kind, key, value) in rows {
                    params.extend([kind as &dyn rusqlite::ToSql, key, value]);
                    bytes += 48 + value.len() as u64;
                }
                self.execute(StatementKind::OperationRecord, sql, &params, bytes)?;
            }
        }
        Ok(())
    }

    /// First eligible keys only, excluding exactly one retained root. Deleting
    /// a candidate may insert lower keys; the next window starts from the first
    /// eligible key again. No continuation cursor skips such children.
    pub fn indexed_operation_record_first_keys(
        &self,
        scope: IndexedOperationRecordScope,
        kind: u32,
        excluded_root: [u8; 32],
    ) -> OverlayResult<Vec<[u8; 32]>> {
        self.indexed_operation_record_keys(scope, kind, Some(excluded_root))
    }

    /// First keys with an optional exact exclusion. None excludes nothing;
    /// every 32-byte identity, including all-zero bytes, is representable.
    pub fn indexed_operation_record_keys(
        &self,
        scope: IndexedOperationRecordScope,
        kind: u32,
        excluded_root: Option<[u8; 32]>,
    ) -> OverlayResult<Vec<[u8; 32]>> {
        self.fence_operation(scope.owner, false)?;
        let file = scope.file_scope.to_be_bytes();
        let operation = integer(scope.owner.owner)?;
        let kind = i64::from(kind);
        let prefix: [&dyn rusqlite::ToSql; 3] = [&operation, &file.as_slice(), &kind];
        let decode = |r: &rusqlite::Row<'_>| {
            let key: Vec<u8> = r.get(0)?;
            key.try_into().map_err(|_| rusqlite::Error::InvalidQuery)
        };
        match excluded_root {
            Some(root) => self.query(
                StatementKind::OperationRecord,
                sql::INDEXED_OPERATION_RECORD_KEYS,
                &[prefix[0], prefix[1], prefix[2], &root.as_slice()],
                64,
                decode,
            ),
            None => self.query(
                StatementKind::OperationRecord,
                sql::INDEXED_OPERATION_RECORD_ALL_KEYS,
                &prefix,
                32,
                decode,
            ),
        }
    }

    /// Non-destructive complete-key enumeration within one retained operation
    /// scope. None includes every identity; Some is an exclusive full-key seek.
    /// Membership must be sealed by the owning caller for a complete pass.
    pub fn indexed_operation_record_keys_after(
        &self,
        scope: IndexedOperationRecordScope,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> OverlayResult<Vec<[u8; 32]>> {
        let Some(after) = after else {
            return self.indexed_operation_record_keys(scope, kind, None);
        };
        self.fence_operation(scope.owner, false)?;
        let file = scope.file_scope.to_be_bytes();
        self.query(
            StatementKind::OperationRecord,
            sql::INDEXED_OPERATION_RECORD_KEYS_AFTER,
            &[
                &integer(scope.owner.owner)?,
                &file.as_slice(),
                &i64::from(kind),
                &after.as_slice(),
            ],
            64,
            |r| {
                let key: Vec<u8> = r.get(0)?;
                key.try_into().map_err(|_| rusqlite::Error::InvalidQuery)
            },
        )
    }

    /// Keys after `after` (None: from the first) with their values, in key
    /// order: at most `RECORD_ROWS` rows, stopped before the row that would take
    /// the window past one record envelope. The first row is always returned,
    /// so a window pages and never refuses; the caller continues after its
    /// last key. The flag says no row of the kind follows the window.
    pub fn indexed_operation_record_entries_after(
        &self,
        scope: IndexedOperationRecordScope,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> OverlayResult<Window> {
        self.fence_operation(scope.owner, false)?;
        let file = scope.file_scope.to_be_bytes();
        let operation = integer(scope.owner.owner)?;
        let kind = i64::from(kind);
        let mut bytes = 0_usize;
        let mut stopped = false;
        // A row past the envelope is stepped but its value is never copied.
        let decode = |r: &rusqlite::Row<'_>| {
            if stopped {
                return Ok(None);
            }
            let key: Vec<u8> = r.get(0)?;
            let key: [u8; 32] = key.try_into().map_err(|_| rusqlite::Error::InvalidQuery)?;
            let length = match r.get_ref(1)? {
                rusqlite::types::ValueRef::Blob(value) => value.len(),
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            if bytes != 0 && bytes.saturating_add(length) > OPERATION_RECORD_BYTES {
                stopped = true;
                return Ok(None);
            }
            bytes = bytes.saturating_add(length);
            Ok(Some((key, r.get::<_, Vec<u8>>(1)?)))
        };
        let rows = match after {
            Some(after) => self.query(
                StatementKind::OperationRecord,
                sql::INDEXED_OPERATION_RECORD_ENTRIES_AFTER,
                &[&operation, &file.as_slice(), &kind, &after.as_slice()],
                64,
                decode,
            )?,
            None => self.query(
                StatementKind::OperationRecord,
                sql::INDEXED_OPERATION_RECORD_ENTRIES,
                &[&operation, &file.as_slice(), &kind],
                32,
                decode,
            )?,
        };
        let ended = rows.len() < RECORD_ROWS && !stopped;
        let entries = rows.into_iter().map_while(|row| row).collect();
        Ok((entries, ended))
    }
}
