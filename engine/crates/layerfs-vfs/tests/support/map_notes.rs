//! In-memory `IndexedEditBacking` test double with private per-scope rows.
#![allow(dead_code)]
use layerfs_content::{
    ContentResult, EditRecordApply, EditRecordChange, EditRecordExpected, EditRecordKey,
    IndexedEditBacking, IndexedRecordPage,
};
use layerfs_overlay::OPERATION_RECORD_BYTES;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

pub type SharedRows = Rc<RefCell<BTreeMap<(u64, u32, [u8; 32]), Vec<u8>>>>;
pub type OversizedScopes = Rc<RefCell<BTreeSet<u64>>>;

const WINDOW: usize = 64;

/// Applies a CAS batch atomically to one scope's rows: all expected pre-states
/// are checked first and the first mismatch answers `NotApplied` with nothing
/// written.
pub fn apply_cas(
    rows: &mut BTreeMap<(u64, u32, [u8; 32]), Vec<u8>>,
    file_scope: u64,
    changes: Vec<EditRecordChange>,
) -> EditRecordApply {
    for (index, change) in changes.iter().enumerate() {
        let key = (file_scope, change.key.kind, change.key.key);
        let actual = rows.get(&key).cloned();
        let fits = match &change.expected {
            EditRecordExpected::Missing => actual.is_none(),
            EditRecordExpected::ExactBytes(bytes) => actual.as_ref() == Some(bytes),
        };
        if !fits {
            return EditRecordApply::NotApplied {
                index,
                key: change.key,
                actual,
            };
        }
    }
    for change in changes {
        let key = (file_scope, change.key.kind, change.key.key);
        match change.value {
            Some(value) => {
                rows.insert(key, value);
            }
            None => {
                rows.remove(&key);
            }
        }
    }
    EditRecordApply::Applied
}

/// One key-ordered window of `(key, value)` rows strictly after `after`: at
/// most 64 rows and 64 KiB of values, and whether the kind ends there.
pub fn page_for(
    rows: &BTreeMap<(u64, u32, [u8; 32]), Vec<u8>>,
    file_scope: u64,
    kind: u32,
    after: Option<[u8; 32]>,
) -> IndexedRecordPage {
    let mut out: Vec<([u8; 32], Vec<u8>)> = Vec::new();
    let mut bytes = 0usize;
    for ((_, _, raw), value) in rows
        .iter()
        .filter(|((fs, k, _), _)| *fs == file_scope && *k == kind)
    {
        if after.is_some_and(|a| raw <= &a) {
            continue;
        }
        if out.len() >= WINDOW
            || (!out.is_empty() && bytes.saturating_add(value.len()) > OPERATION_RECORD_BYTES)
        {
            break;
        }
        bytes += value.len();
        out.push((*raw, value.clone()));
    }
    let cursor = out.last().map(|(key, _)| *key).or(after);
    let more = rows.iter().any(|((fs, k, raw), _)| {
        *fs == file_scope && *k == kind && cursor.is_none_or(|c| raw > &c)
    });
    (out, !more)
}

pub struct MapNotes {
    rows: SharedRows,
    file_scope: u64,
    oversized: Option<OversizedScopes>,
}
impl MapNotes {
    pub fn new(rows: SharedRows, file_scope: u64, oversized: Option<OversizedScopes>) -> Self {
        Self {
            rows,
            file_scope,
            oversized,
        }
    }
}
impl IndexedEditBacking for MapNotes {
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        let found = self
            .rows
            .borrow()
            .get(&(self.file_scope, key.kind, key.key))
            .cloned();
        if let Some(value) = found {
            let oversize = self
                .oversized
                .as_ref()
                .is_some_and(|set| set.borrow().contains(&self.file_scope));
            if oversize {
                let mut big = Vec::with_capacity(OPERATION_RECORD_BYTES + 1);
                big.extend_from_slice(&value);
                return Ok(Some(big));
            }
            return Ok(Some(value));
        }
        Ok(None)
    }
    fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        keys.iter().map(|key| self.get(*key)).collect()
    }
    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<IndexedRecordPage>> {
        let rows = self.rows.borrow();
        Ok(Some(page_for(&rows, self.file_scope, kind, after)))
    }
    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        Ok(apply_cas(
            &mut self.rows.borrow_mut(),
            self.file_scope,
            changes,
        ))
    }
    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        let rows = self.rows.borrow();
        let mut keys: Vec<[u8; 32]> = rows
            .keys()
            .filter(|(fs, k, raw)| {
                *fs == self.file_scope && *k == kind && after.is_none_or(|a| raw > &a)
            })
            .map(|(_, _, raw)| *raw)
            .collect();
        keys.sort_unstable();
        keys.truncate(WINDOW);
        Ok(keys)
    }
}

/// Fresh private notes for one standalone call or file.
pub fn standalone_notes() -> Box<dyn IndexedEditBacking> {
    Box::new(MapNotes::new(
        Rc::new(RefCell::new(BTreeMap::new())),
        0,
        None,
    ))
}
