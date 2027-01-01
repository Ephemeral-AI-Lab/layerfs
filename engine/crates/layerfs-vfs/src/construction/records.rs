//! Content-owned meanings over a Commit's private working notes.
use crate::WorkspaceError;
use layerfs_content::{
    ContentError, ContentResult, EditRecordApply, EditRecordChange, EditRecordExpected,
    EditRecordKey, IndexedEditBacking, IndexedRecordPage,
};
use layerfs_overlay::{IndexedOperationRecordScope, OPERATION_RECORD_BYTES, RECORD_ROWS};
use std::fmt;

/// Source-scoped conversion/service-copy observations, not whole-operation
/// copies, SQL bytes, phase residency or eligible debt. Saturation is explicit.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EditBackingWork {
    pub calls: u64,
    pub converted_changes: u64,
    pub conversion_allocations: u64,
    pub peak_conversion_heap_bytes: usize,
    pub copied_reply_bytes: u64,
    pub reply_allocations: u64,
    pub peak_reply_capacity_bytes: usize,
    pub terminal_calls: u64,
    pub saturated: bool,
}
fn add(counter: &mut u64, value: u64, saturated: &mut bool) {
    match counter.checked_add(value) {
        Some(next) => *counter = next,
        None => {
            *counter = u64::MAX;
            *saturated = true;
        }
    }
}
/// Original pre-admission input retained if its actual capacity exceeds the
/// fixed job envelope. It has not been submitted or partially converted.
#[derive(Debug)]
pub struct EditInputRefusal {
    pub retained_bytes: Option<usize>,
    pub changes: Vec<EditRecordChange>,
}
impl fmt::Display for EditInputRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "indexed edit input refusal: retained={:?}, changes={}",
            self.retained_bytes,
            self.changes.len()
        )
    }
}
impl std::error::Error for EditInputRefusal {}
/// Explicit handoff of the scope and first original failure. Dropping this
/// value releases no engine operation owner; the caller performs real fences.
#[derive(Debug)]
pub struct EditBackingCustody {
    pub scope: IndexedOperationRecordScope,
    pub failure: Option<WorkspaceError>,
    pub work: EditBackingWork,
}
/// A Commit's private notes adapter. It acquires no overlay owner or database
/// connection and writes no operation-record rows. A first backing failure
/// permanently ends its requests.
pub struct NoteRecords<
    B: layerfs_content::IndexedEditBacking + ?Sized = dyn layerfs_content::IndexedEditBacking,
> {
    backing: Box<B>,
    scope: IndexedOperationRecordScope,
    failure: Option<WorkspaceError>,
    work: EditBackingWork,
}
impl<B: layerfs_content::IndexedEditBacking + ?Sized> NoteRecords<B> {
    pub fn new(backing: Box<B>, scope: IndexedOperationRecordScope) -> Self {
        Self {
            backing,
            scope,
            failure: None,
            work: EditBackingWork::default(),
        }
    }
    pub const fn scope(&self) -> IndexedOperationRecordScope {
        self.scope
    }
    pub fn failure(&self) -> Option<&WorkspaceError> {
        self.failure.as_ref()
    }
    pub const fn work(&self) -> EditBackingWork {
        self.work
    }
    /// Hands custody metadata back and drops the private backing with it.
    pub fn into_custody(self) -> EditBackingCustody {
        let (custody, _backing) = self.into_backing_custody();
        custody
    }
    /// Hands custody metadata and the live backing back (namespace notes are
    /// still read for size and binding hints after the build).
    pub fn into_backing_custody(self) -> (EditBackingCustody, Box<B>) {
        let Self {
            backing,
            scope,
            failure,
            work,
        } = self;
        (
            EditBackingCustody {
                scope,
                failure,
                work,
            },
            backing,
        )
    }
    fn ready(&mut self) -> ContentResult<()> {
        if self.failure.is_some() {
            add(&mut self.work.terminal_calls, 1, &mut self.work.saturated);
            Err(ContentError::ProviderFailure {
                what: "indexed edit backing terminal",
            })
        } else {
            Ok(())
        }
    }
    fn failed(&mut self, error: ContentError) -> ContentError {
        if self.failure.is_none() {
            self.failure = Some(WorkspaceError::Content(error));
        }
        ContentError::ProviderFailure {
            what: "indexed edit backing original refusal",
        }
    }
    fn counted(&mut self) {
        add(&mut self.work.calls, 1, &mut self.work.saturated);
    }
    pub fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.ready()?;
        self.counted();
        match self.backing.get(key) {
            Ok(value) => Ok(value),
            Err(error) => Err(self.failed(error)),
        }
    }
    pub fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        self.ready()?;
        if keys.len() > RECORD_ROWS {
            return Err(ContentError::BoundedCapacityExceeded {
                what: "indexed record key list",
                limit: RECORD_ROWS as u64,
                actual: keys.len() as u64,
            });
        }
        self.counted();
        match self.backing.get_many(keys) {
            Ok(values) => Ok(values),
            Err(error) => Err(self.failed(error)),
        }
    }
    pub(crate) fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<IndexedRecordPage> {
        self.ready()?;
        self.counted();
        match self.backing.entries_after(kind, after) {
            Ok(Some(page)) => Ok(page),
            Ok(None) => Err(self.failed(ContentError::InvalidRecord(
                "captured notes window unavailable",
            ))),
            Err(error) => Err(self.failed(error)),
        }
    }
    pub fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        self.ready()?;
        let input = retained(&changes);
        let input_bytes = match input {
            Some(bytes) if bytes <= OPERATION_RECORD_BYTES => bytes,
            _ => {
                self.failure = Some(WorkspaceError::Service(Box::new(EditInputRefusal {
                    retained_bytes: input,
                    changes,
                })));
                return Err(ContentError::ProviderFailure {
                    what: "indexed edit input admission",
                });
            }
        };
        self.work.peak_conversion_heap_bytes =
            self.work.peak_conversion_heap_bytes.max(input_bytes);
        add(
            &mut self.work.converted_changes,
            changes.len() as u64,
            &mut self.work.saturated,
        );
        self.counted();
        match self.backing.apply(changes) {
            Ok(applied @ EditRecordApply::Applied) => Ok(applied),
            Ok(not @ EditRecordApply::NotApplied { .. }) => {
                if self.failure.is_none() {
                    self.failure = Some(WorkspaceError::Content(ContentError::ProviderFailure {
                        what: "notes deciding record refusal",
                    }));
                }
                Ok(not)
            }
            Err(error) => Err(self.failed(error)),
        }
    }
    pub fn keys_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Vec<[u8; 32]>> {
        self.ready()?;
        self.counted();
        match self.backing.keys_after(kind, after) {
            Ok(keys) => Ok(keys),
            Err(error) => Err(self.failed(error)),
        }
    }
}
impl<B: layerfs_content::IndexedEditBacking + ?Sized> IndexedEditBacking for NoteRecords<B> {
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        NoteRecords::get(self, key)
    }
    fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        NoteRecords::get_many(self, keys)
    }
    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<IndexedRecordPage>> {
        NoteRecords::entries_after(self, kind, after).map(Some)
    }
    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        NoteRecords::apply(self, changes)
    }
    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        NoteRecords::keys_after(self, kind, after)
    }
}
fn retained(changes: &Vec<EditRecordChange>) -> Option<usize> {
    let mut bytes = changes
        .capacity()
        .checked_mul(std::mem::size_of::<EditRecordChange>())?;
    for change in changes {
        if let EditRecordExpected::ExactBytes(value) = &change.expected {
            bytes = bytes.checked_add(value.capacity())?;
        }
        if let Some(value) = &change.value {
            bytes = bytes.checked_add(value.capacity())?;
        }
    }
    Some(bytes)
}
