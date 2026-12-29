//! One first-original-failure owner shared by all short record/read methods.
use super::owner::CapturedFileWork;
use crate::{IndexedConstructionRecords, OverlayOperationRecords, WorkspaceError};
use layerfs_content::file::edit::EDITS_AHEAD;
use layerfs_content::{
    ContentError, ContentResult, Edit, EditRecordApply, EditRecordChange, EditRecordExpected,
    EditRecordKey, IndexedEditBacking,
};
use layerfs_overlay::OPERATION_RECORD_BYTES;
use std::{cell::RefCell, collections::VecDeque, ops::Deref};

pub(super) const CONTEXT: u32 = 0x4346_0000;
pub(super) const EDITS: u32 = 0x4346_0001;
/// Edits of one record of the plan; the last record holds the rest.
pub(super) const RECORD_EDITS: usize = 64;
/// One edit in a record: its start, its end and the length it puts there.
const EDIT_BYTES: usize = 24;
/// Edits of the plan kept in memory: those the construction looks ahead at and
/// the rest of the records the last job read for them.
const HELD_EDITS: usize = EDITS_AHEAD + OPERATION_RECORD_BYTES / EDIT_BYTES;
pub(super) struct State<'a, P: OverlayOperationRecords + ?Sized> {
    pub records: IndexedConstructionRecords<'a, P>,
    pub failure: Option<WorkspaceError>,
    pub work: CapturedFileWork,
    /// The edits of the plan read last, in order, and the index of the first
    /// of them: at most [`HELD_EDITS`].
    pub window: (usize, VecDeque<Edit>),
}
pub(super) struct Shared<'a, P: OverlayOperationRecords + ?Sized>(RefCell<State<'a, P>>);
impl<'a, P: OverlayOperationRecords + ?Sized> Shared<'a, P> {
    pub fn new(state: State<'a, P>) -> Self {
        Self(RefCell::new(state))
    }
    pub fn into_inner(self) -> State<'a, P> {
        self.0.into_inner()
    }
}
impl<'a, P: OverlayOperationRecords + ?Sized> Deref for Shared<'a, P> {
    type Target = RefCell<State<'a, P>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl<P: OverlayOperationRecords + ?Sized> State<'_, P> {
    pub fn ready(&self) -> ContentResult<()> {
        if self.failure.is_some() || self.records.failure().is_some() {
            Err(ContentError::ProviderFailure {
                what: "captured file terminal",
            })
        } else {
            Ok(())
        }
    }
    pub fn original(&mut self, original: WorkspaceError) -> ContentError {
        if self.failure.is_none() && self.records.failure().is_none() {
            self.failure = Some(original);
        }
        ContentError::ProviderFailure {
            what: "captured file original refusal",
        }
    }
    pub fn content(&mut self, original: ContentError) -> ContentError {
        if self.failure.is_none() && self.records.failure().is_none() {
            self.failure = Some(WorkspaceError::Content(original.clone()));
        }
        original
    }
    pub fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<()> {
        self.ready()?;
        match self.records.apply(changes) {
            Ok(EditRecordApply::Applied) => Ok(()),
            Ok(EditRecordApply::NotApplied { .. }) => Err(ContentError::ProviderFailure {
                what: "captured file deciding record refusal",
            }),
            Err(original) => Err(self.content(original)),
        }
    }
    pub fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.ready()?;
        let result = self.records.get(key);
        let value = result.map_err(|error| self.content(error))?;
        if let Some(value) = &value {
            if value.capacity() > OPERATION_RECORD_BYTES {
                return Err(self.content(ContentError::BoundedCapacityExceeded {
                    what: "captured record returned capacity",
                    limit: OPERATION_RECORD_BYTES as u64,
                    actual: value.capacity() as u64,
                }));
            }
        }
        Ok(value)
    }
    /// A kind's rows after `after`, in key order: one window as one read job.
    pub fn entries_after(
        &mut self,
        kind: u32,
        after: Option<EditRecordKey>,
    ) -> ContentResult<Vec<([u8; 32], Vec<u8>)>> {
        self.ready()?;
        let result = self.records.entries_after(kind, after.map(|key| key.key));
        result
            .map(|(rows, _)| rows)
            .map_err(|error| self.content(error))
    }
    /// The plan's edit `index`, when the window holds it.
    pub fn held(&self, index: usize) -> Option<Edit> {
        let (first, edits) = &self.window;
        edits.get(index.checked_sub(*first)?).copied()
    }
    /// Keeps the edits read from `index` on, with those before them that a
    /// source reading ahead still goes through.
    pub fn hold(&mut self, index: usize, read: Vec<Edit>) {
        let (first, edits) = &mut self.window;
        if *first + edits.len() != index {
            edits.clear();
            *first = index;
        }
        edits.extend(read);
        let passed = edits.len().saturating_sub(HELD_EDITS);
        edits.drain(..passed);
        *first += passed;
    }
}
pub(super) fn key(kind: u32, number: u64) -> EditRecordKey {
    let mut key = [0; 32];
    key[..8].copy_from_slice(&number.to_be_bytes());
    EditRecordKey { kind, key }
}
pub(super) fn change(kind: u32, number: u64, value: Vec<u8>) -> EditRecordChange {
    EditRecordChange {
        key: key(kind, number),
        expected: EditRecordExpected::Missing,
        value: Some(value),
    }
}
/// The value of the record that holds `edits`, which follow one another.
pub(super) fn encode(edits: &[Edit]) -> Vec<u8> {
    let mut value = Vec::with_capacity(1 + EDIT_BYTES * edits.len());
    value.push(2);
    for edit in edits {
        value.extend_from_slice(&edit.start().to_be_bytes());
        value.extend_from_slice(&edit.end().to_be_bytes());
        value.extend_from_slice(&edit.replacement_len().to_be_bytes());
    }
    value
}
pub(super) fn decode(value: &[u8]) -> ContentResult<Vec<Edit>> {
    let edits = match value.split_first() {
        Some((2, edits)) if edits.len() % EDIT_BYTES == 0 => edits,
        _ => return Err(ContentError::InvalidRecord("captured file edit record")),
    };
    let decode = |edit: &[u8]| {
        let read = |at| {
            edit[at..at + 8]
                .try_into()
                .map(u64::from_be_bytes)
                .map_err(|_| ContentError::UnexpectedEof)
        };
        let edit = Edit::new(read(0)?, read(8)?, read(16)?);
        if edit.start() > edit.end() {
            return Err(ContentError::InvalidEdit {
                what: "captured file edit range",
            });
        }
        Ok(edit)
    };
    edits.chunks_exact(EDIT_BYTES).map(decode).collect()
}
