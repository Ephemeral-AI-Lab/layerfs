//! Caller-owned indexed edit records, independent of database/runtime types.
use crate::ContentResult;

/// Complete raw record key; Content owns the meaning of its domain kind.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct EditRecordKey {
    /// Record domain, independent of canonical object identity.
    pub kind: u32,
    /// All32bytes of the record identity.
    pub key: [u8; 32],
}
/// Exact guarded pre-state of one record.
#[derive(Debug, Eq, PartialEq)]
pub enum EditRecordExpected {
    /// The target must be absent.
    Missing,
    /// The target must contain these exact original bytes.
    ExactBytes(Vec<u8>),
}
/// One raw change in a strictly ordered unique bounded batch.
#[derive(Debug, Eq, PartialEq)]
pub struct EditRecordChange {
    /// Complete target key.
    pub key: EditRecordKey,
    /// Original expected state, checked before every batch effect.
    pub expected: EditRecordExpected,
    /// Some writes a BLOB (including empty); None deletes.
    pub value: Option<Vec<u8>>,
}
/// Original atomic application outcome; NotApplied permits no replay.
#[derive(Debug, Eq, PartialEq)]
pub enum EditRecordApply {
    /// Every change was applied atomically.
    Applied,
    /// No record changed. The provider retains original underlying custody.
    NotApplied {
        /// Deciding target's position in the original ordered batch.
        index: usize,
        /// Complete deciding key.
        key: EditRecordKey,
        /// Original actual bounded value, or absence.
        actual: Option<Vec<u8>>,
    },
}
/// One bounded sequential page of indexed key/value rows and its end flag.
pub type IndexedRecordPage = (Vec<([u8; 32], Vec<u8>)>, bool);

/// A single caller-bound operation/file scope. Methods are short bounded jobs;
/// the provider retains the first original refusal/completion and becomes
/// terminal. Scope acquisition/release and actual consumer fences belong to the
/// caller. Drop performs no release, retry or guessed cleanup.
pub trait IndexedEditBacking {
    /// One bounded original raw value.
    fn get(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>>;
    /// Last read of a sealed record. Leave an absent key absent and never
    /// replay a refused deletion. An exclusive in-memory owner can consume
    /// the slot directly without copying the value for a separate guard.
    fn take(&mut self, key: EditRecordKey) -> ContentResult<Option<Vec<u8>>> {
        let Some(value) = self.get(key)? else {
            return Ok(None);
        };
        let deletion = EditRecordChange {
            key,
            expected: EditRecordExpected::ExactBytes(value.clone()),
            value: None,
        };
        match self.apply(vec![deletion])? {
            EditRecordApply::Applied => Ok(Some(value)),
            EditRecordApply::NotApplied { .. } => {
                Err(crate::ContentError::InvalidRecord("sealed record changed"))
            }
        }
    }
    /// Original raw values of several keys, in the order asked, as one job
    /// where the provider can serve them together: at most 64 keys whose values
    /// fit one 64KiB envelope. The default asks for each key in turn, so its
    /// first refusal is the first refused key's.
    fn get_many(&mut self, keys: &[EditRecordKey]) -> ContentResult<Vec<Option<Vec<u8>>>> {
        keys.iter().map(|key| self.get(*key)).collect()
    }
    /// A key/value page strictly after the given key. The eager copy holds
    /// at most 64 records and 64 KiB of value bytes. None selects the
    /// provider's ordinary point interface before any effects or refusal.
    fn entries_after(
        &mut self,
        _kind: u32,
        _after: Option<[u8; 32]>,
    ) -> ContentResult<Option<IndexedRecordPage>> {
        Ok(None)
    }
    /// No further reads of this kind through the inclusive key. A provider
    /// may reclaim complete pages, leaving the boundary page until later.
    fn release_prefix(&mut self, _through: EditRecordKey) -> ContentResult<()> {
        Ok(())
    }
    /// The caller is done with every record kind in this inclusive range.
    /// No cursor or future lookup may refer to them. Providers can reclaim
    /// that memory immediately or retain it until the operation ends.
    fn release_kinds(&mut self, _first: u32, _last: u32) -> ContentResult<()> {
        Ok(())
    }
    /// One sorted unique guarded batch within a 64 KiB retained-capacity envelope.
    fn apply(&mut self, changes: Vec<EditRecordChange>) -> ContentResult<EditRecordApply>;
    /// Non-destructive sorted window of at most 64 complete keys strictly after
    /// `after`. None starts before every identity, including all-zero bytes.
    /// The caller seals membership before a pass; this is no snapshot across
    /// independently mutating jobs. Providers without this capability refuse
    /// explicitly rather than collect state or substitute destructive traversal.
    fn keys_after(&mut self, _kind: u32, _after: Option<[u8; 32]>) -> ContentResult<Vec<[u8; 32]>> {
        Err(crate::ContentError::ProviderFailure {
            what: "indexed construction key enumeration unavailable",
        })
    }
}
