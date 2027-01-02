//! Independent guarded map for testing captured construction without the Store.
#![allow(dead_code)]
use layerfs_content::{
    ContentResult, EditRecordApply, EditRecordChange, EditRecordExpected, EditRecordKey,
    IndexedEditBacking, IndexedRecordPage,
};
use std::collections::BTreeMap;

pub type Rows = BTreeMap<EditRecordKey, Vec<u8>>;

pub enum Visit<'a> {
    Get(EditRecordKey),
    Apply(&'a [EditRecordChange]),
    Window(u32, Option<[u8; 32]>, &'a [[u8; 32]]),
}

pub trait Observer {
    fn visit(&self, _serial: u64, _visit: Visit<'_>) -> ContentResult<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct Notes<'a> {
    pub namespace: Rows,
    pub file: Rows,
    pub calls: u64,
    pub oversized: bool,
    pub observer: Option<&'a dyn Observer>,
    pub serial: u64,
}
impl layerfs_vfs::CommitNotes for Notes<'_> {
    fn records(&mut self, serial: u64) -> &mut dyn IndexedEditBacking {
        self.serial = serial;
        self
    }
    fn finish_file(&mut self) {
        self.file.clear();
    }
}
impl Notes<'_> {
    fn rows(&mut self) -> &mut Rows {
        if self.serial == 0 {
            &mut self.namespace
        } else {
            &mut self.file
        }
    }
    fn visit(&mut self, visit: Visit<'_>) -> ContentResult<()> {
        self.calls += 1;
        if let Some(observer) = self.observer {
            observer.visit(self.serial, visit)?;
        }
        Ok(())
    }
}
impl IndexedEditBacking for Notes<'_> {
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.visit(Visit::Get(key))?;
        let mut value = self.rows().get(&key).cloned();
        if self.oversized {
            if let Some(bytes) = &mut value {
                bytes.reserve(65_537);
            }
        }
        Ok(value)
    }
    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        self.visit(Visit::Apply(&changes))?;
        let rows = self.rows();
        for (index, change) in changes.iter().enumerate() {
            let key = change.key;
            let expected = match &change.expected {
                EditRecordExpected::Missing => None,
                EditRecordExpected::ExactBytes(bytes) => Some(bytes),
            };
            if rows.get(&key) != expected {
                return Ok(EditRecordApply::NotApplied {
                    index,
                    key,
                    actual: rows.get(&key).cloned(),
                });
            }
        }
        for change in changes {
            match change.value {
                Some(bytes) => rows.insert(change.key, bytes),
                None => rows.remove(&change.key),
            };
        }
        Ok(EditRecordApply::Applied)
    }
    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        let (rows, _) = self.entries_after(kind, after)?.unwrap();
        Ok(rows.into_iter().map(|row| row.0).collect())
    }
    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<IndexedRecordPage>> {
        let start = EditRecordKey {
            kind,
            key: after.unwrap_or_default(),
        };
        let mut rows = Vec::new();
        let mut bytes = 0;
        let mut ended = true;
        for (key, value) in self
            .rows()
            .range(start..)
            .take_while(|(key, _)| key.kind == kind)
        {
            if Some(key.key) == after {
                continue;
            }
            bytes += value.len();
            if rows.len() == 64 || bytes > 65536 {
                ended = false;
                break;
            }
            rows.push((key.key, value.clone()));
        }
        let keys: Vec<_> = rows.iter().map(|row| row.0).collect();
        self.visit(Visit::Window(kind, after, &keys))?;
        Ok(Some((rows, ended)))
    }
}
