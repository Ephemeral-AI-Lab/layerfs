//! One first-original-failure owner, the sealed record kinds and their codecs.
use crate::construction::outcome::{nanos, CapturedNamespaceWork};
use crate::{
    CapturedFileCustody, IndexedConstructionRecords, OperationRecordWindow,
    OverlayOperationRecords, WorkspaceError,
};
use layerfs_content::{
    filesystem::{FilesystemRootId, InodeScope},
    object::inode_leaf::{decode_inode_value, encode_inode_value, InodeValue},
    ContentError, ContentResult, EditRecordApply, EditRecordChange, EditRecordExpected,
    EditRecordKey, IndexedEditBacking, ObjectId,
};
use layerfs_overlay::{CapturedReader, OperationOwner, OPERATION_RECORD_BYTES};
use std::{cell::RefCell, ops::Deref, time::Instant};

// Producer kinds 0x434E_0000..=0x434E_000F share the operation's file scope 0
// with Content's filesystem kinds; each changed file has its own file scope.
pub(crate) const CONTEXT: u32 = 0x434E_0000;
/// Parent serial to its exact captured change count.
pub(crate) const HEADER: u32 = 0x434E_0001;
/// Serial to its typed final inode value, behind its rank among the fresh ones.
pub(crate) const VALUE: u32 = 0x434E_0002;

/// Exact inputs of one attempt, fixed before the first record is written.
#[derive(Clone, Copy)]
pub(crate) struct Facts {
    pub reader: CapturedReader,
    pub operation: OperationOwner,
    pub scope: InodeScope,
    pub profile: ObjectId,
    pub root: FilesystemRootId,
    pub root_serial: u64,
}
/// The three declared row totals the sealed context binds, and the first
/// fresh serial, 0 without one.
#[derive(Clone, Copy, Default)]
pub(crate) struct Totals {
    pub headers: u64,
    pub values: u64,
    pub fresh: u64,
    pub first_fresh: u64,
}
pub(crate) struct State<'a, P: OverlayOperationRecords + ?Sized> {
    pub records: IndexedConstructionRecords<'a, P>,
    pub failure: Option<WorkspaceError>,
    pub file: Option<Box<CapturedFileCustody>>,
    pub work: CapturedNamespaceWork,
    /// Running time of this adapter's record jobs; the driver splits it by phase.
    pub record_ns: u64,
}
pub(crate) struct Shared<'a, P: OverlayOperationRecords + ?Sized>(RefCell<State<'a, P>>);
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
/// Work counters saturate: they are observations, never an admission limit.
pub(crate) fn add(counter: &mut u64, value: u64) {
    *counter = counter.saturating_add(value);
}
impl<P: OverlayOperationRecords + ?Sized> State<'_, P> {
    fn vacant(&self) -> bool {
        self.failure.is_none() && self.file.is_none() && self.records.failure().is_none()
    }
    pub fn ready(&self) -> ContentResult<()> {
        if self.vacant() {
            Ok(())
        } else {
            Err(ContentError::ProviderFailure {
                what: "captured namespace terminal",
            })
        }
    }
    pub fn original(&mut self, original: WorkspaceError) -> ContentError {
        if self.vacant() {
            self.failure = Some(original);
        }
        ContentError::ProviderFailure {
            what: "captured namespace original refusal",
        }
    }
    pub fn content(&mut self, original: ContentError) -> ContentError {
        if self.vacant() {
            self.failure = Some(WorkspaceError::Content(original.clone()));
        }
        original
    }
    /// Retains the failing file's whole custody; its own failure stays inside.
    pub fn file(&mut self, custody: CapturedFileCustody) -> ContentError {
        if self.vacant() {
            self.file = Some(Box::new(custody));
        }
        ContentError::ProviderFailure {
            what: "captured namespace file refusal",
        }
    }
    pub fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<()> {
        self.ready()?;
        add(&mut self.work.record_jobs, 1);
        let started = Instant::now();
        let applied = self.records.apply(changes);
        add(&mut self.record_ns, nanos(started));
        match applied {
            Ok(EditRecordApply::Applied) => Ok(()),
            Ok(EditRecordApply::NotApplied { .. }) => Err(ContentError::ProviderFailure {
                what: "captured namespace deciding record refusal",
            }),
            Err(original) => Err(self.content(original)),
        }
    }
    pub fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        self.ready()?;
        add(&mut self.work.record_jobs, 1);
        let started = Instant::now();
        let result = self.records.get(key);
        add(&mut self.record_ns, nanos(started));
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
    /// The values of at most `RECORD_ROWS` keys, in the order asked, as one
    /// record job.
    pub fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        self.ready()?;
        add(&mut self.work.record_jobs, 1);
        let started = Instant::now();
        let result = self.records.get_many(keys);
        add(&mut self.record_ns, nanos(started));
        let values = result.map_err(|error| self.content(error))?;
        self.bounded(values)
    }
    /// The values, unless one of them was returned with too much capacity.
    fn bounded(&mut self, values: Vec<Option<Vec<u8>>>) -> ContentResult<Vec<Option<Vec<u8>>>> {
        let mut capacities = values.iter().flatten().map(Vec::capacity);
        match capacities.find(|capacity| *capacity > OPERATION_RECORD_BYTES) {
            None => Ok(values),
            Some(actual) => Err(self.content(ContentError::BoundedCapacityExceeded {
                what: "captured record returned capacity",
                limit: OPERATION_RECORD_BYTES as u64,
                actual: actual as u64,
            })),
        }
    }
    /// One call of Content's own state over `keys` keys, counted and timed.
    fn backing<T>(
        &mut self,
        keys: usize,
        call: impl FnOnce(&mut IndexedConstructionRecords<'_, P>) -> ContentResult<T>,
    ) -> ContentResult<T> {
        self.ready()?;
        add(&mut self.work.backing_calls, 1);
        add(&mut self.work.backing_keys, keys as u64);
        let started = Instant::now();
        let result = call(&mut self.records);
        add(&mut self.work.backing_ns, nanos(started));
        result.map_err(|error| self.content(error))
    }
    /// One key-ordered window of a kind's rows as one record job.
    pub fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<OperationRecordWindow> {
        self.ready()?;
        add(&mut self.work.record_jobs, 1);
        add(&mut self.work.window_jobs, 1);
        let started = Instant::now();
        let result = self.records.entries_after(kind, after);
        add(&mut self.record_ns, nanos(started));
        let window = result.map_err(|error| self.content(error))?;
        if let Some(actual) = window
            .0
            .iter()
            .map(|(_, value)| value.capacity())
            .find(|capacity| *capacity > OPERATION_RECORD_BYTES)
        {
            return Err(self.content(ContentError::BoundedCapacityExceeded {
                what: "captured record returned capacity",
                limit: OPERATION_RECORD_BYTES as u64,
                actual: actual as u64,
            }));
        }
        Ok(window)
    }
}
/// The serial is the last eight bytes, big-endian: key order is serial order.
pub(crate) fn key(kind: u32, serial: u64) -> EditRecordKey {
    let mut key = [0; 32];
    key[24..].copy_from_slice(&serial.to_be_bytes());
    EditRecordKey { kind, key }
}
pub(crate) fn serial(key: &[u8; 32]) -> ContentResult<u64> {
    if key[..24].iter().any(|byte| *byte != 0) {
        return Err(ContentError::InvalidRecord("captured namespace record key"));
    }
    key[24..]
        .try_into()
        .map(u64::from_be_bytes)
        .map_err(|_| ContentError::UnexpectedEof)
}
pub(crate) fn change(kind: u32, serial: u64, value: Vec<u8>) -> EditRecordChange {
    EditRecordChange {
        key: key(kind, serial),
        expected: EditRecordExpected::Missing,
        value: Some(value),
    }
}
/// One sealed inode: its dense rank in serial order when it is fresh.
pub(crate) type Sealed = (Option<u64>, InodeValue);
/// The first byte is the inode tag. For a single link with inline
/// metadata, bit 6 marks that the rank replaces the count and the 16
/// padding bytes are absent. Restore both before canonical validation.
pub(crate) fn encode_value((rank, value): Sealed) -> Vec<u8> {
    let rank = rank.map_or(0, |rank| rank + 1).to_be_bytes();
    let mut bytes = encode_inode_value(value);
    if bytes[0] & 0x80 != 0 && value.namespace_ref_count == 1 {
        bytes[0] |= 0x40;
        bytes[1..9].copy_from_slice(&rank);
        bytes[..57].to_vec()
    } else {
        [&bytes[..], &rank].concat()
    }
}
pub(crate) fn decode_value(row: &[u8]) -> ContentResult<Sealed> {
    let bad = || ContentError::InvalidRecord("captured namespace value");
    let mut full = [0; 73];
    let (rank, value) = match row {
        [tag, ..] if tag & 0xc0 == 0xc0 && row.len() == 57 => {
            full[..57].copy_from_slice(row);
            full[0] &= !0x40;
            full[1..9].copy_from_slice(&1u64.to_be_bytes());
            (&row[1..9], &full[..])
        }
        _ => {
            let (value, rank) = row.split_first_chunk::<73>().ok_or_else(bad)?;
            (rank, &value[..])
        }
    };
    let rank = u64::from_be_bytes(rank.try_into().map_err(|_| bad())?).checked_sub(1);
    Ok((rank, decode_inode_value(value)?))
}
pub(crate) fn number(value: u64) -> Vec<u8> {
    value.to_be_bytes().to_vec()
}
pub(crate) fn read_number(value: &[u8], what: &'static str) -> ContentResult<u64> {
    value
        .try_into()
        .map(u64::from_be_bytes)
        .map_err(|_| ContentError::InvalidRecord(what))
}
/// Exact reader identity, base and totals of this attempt's sealed records.
pub(crate) fn context(facts: Facts, totals: Totals, sealed: bool) -> Vec<u8> {
    let mut value = Vec::with_capacity(178);
    value.extend_from_slice(&[1, u8::from(sealed)]);
    for number in [
        facts.reader.capture().engine(),
        facts.reader.owner_id(),
        facts.reader.installed_floor(),
        facts.reader.capture().generation.number() as u64,
        facts.reader.capture().revision as u64,
        facts.root_serial,
        totals.headers,
        totals.values,
        totals.fresh,
        totals.first_fresh,
    ] {
        value.extend_from_slice(&number.to_be_bytes());
    }
    value.extend_from_slice(&facts.reader.root());
    value.extend_from_slice(facts.scope.object().as_bytes());
    value.extend_from_slice(facts.profile.as_bytes());
    value
}
pub(crate) fn verify<P: OverlayOperationRecords + ?Sized>(
    shared: &Shared<'_, P>,
    expected: &[u8],
) -> ContentResult<()> {
    let mut owner = shared.borrow_mut();
    let actual = owner.get(key(CONTEXT, 0))?;
    if actual.as_deref() != Some(expected) {
        return Err(owner.content(ContentError::InvalidRecord("captured namespace context")));
    }
    Ok(())
}
/// Content's filesystem state over the same scope and the same single owner.
pub(crate) struct Backing<'s, 'a, P: OverlayOperationRecords + ?Sized>(pub &'s Shared<'a, P>);
impl<P: OverlayOperationRecords + ?Sized> IndexedEditBacking for Backing<'_, '_, P> {
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        let mut owner = self.0.borrow_mut();
        let value = owner.backing(1, |records| records.get(key))?;
        if let Some(value) = &value {
            if value.capacity() > OPERATION_RECORD_BYTES {
                return Err(owner.content(ContentError::BoundedCapacityExceeded {
                    what: "captured record returned capacity",
                    limit: OPERATION_RECORD_BYTES as u64,
                    actual: value.capacity() as u64,
                }));
            }
        }
        Ok(value)
    }
    fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        let mut owner = self.0.borrow_mut();
        let values = owner.backing(keys.len(), |records| records.get_many(keys))?;
        owner.bounded(values)
    }
    fn entries_after(
        &mut self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> ContentResult<Option<layerfs_content::IndexedRecordPage>> {
        self.0.borrow_mut().entries_after(kind, after).map(Some)
    }
    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply> {
        let keys = changes.len();
        self.0
            .borrow_mut()
            .backing(keys, |records| records.apply(changes))
    }
    fn release_kinds(&mut self, first: u32, last: u32) -> ContentResult<()> {
        if let Some(notes) = self.0.borrow().records.notes {
            notes.borrow_mut().records(0).release_kinds(first, last)?;
        }
        Ok(())
    }
    fn keys_after(&mut self, kind: u32, after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        self.0
            .borrow_mut()
            .backing(1, |records| records.keys_after(kind, after))
    }
}
