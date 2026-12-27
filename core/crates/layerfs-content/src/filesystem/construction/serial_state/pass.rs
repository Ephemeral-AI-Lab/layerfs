//! One pass over every record of a kind, a page at a time.
use super::{codec, SerialState};
use crate::{ContentError, ContentResult, IndexedRecordPage};

/// Every record of one kind in serial order. The pass ends when it has met
/// exactly the records that were written: one the provider lost is refused,
/// and so is one more than those. The kind is sealed for the pass.
pub(crate) struct RecordPass {
    kind: u32,
    written: u64,
    refusal: &'static str,
    after: Option<[u8; 32]>,
    page: std::vec::IntoIter<([u8; 32], Vec<u8>)>,
    seen: u64,
    /// The page in hand is the last: no job asks for another.
    last: bool,
}
impl RecordPass {
    pub fn new(kind: u32, written: u64, refusal: &'static str) -> Self {
        Self {
            kind,
            written,
            refusal,
            after: None,
            page: Vec::new().into_iter(),
            seen: 0,
            last: false,
        }
    }
    /// The next records, at most `limit` and at most one page of them, and
    /// none once the pass has ended.
    pub fn next(
        &mut self,
        state: &SerialState<'_>,
        limit: usize,
    ) -> ContentResult<Vec<(u64, Vec<u8>)>> {
        if self.page.len() == 0 && !self.last {
            let (page, last) = page_after(state, self.kind, self.after)?;
            self.after = page.last().map(|(key, _)| *key).or(self.after);
            self.last = last;
            self.page = page.into_iter();
        }
        let records = self
            .page
            .by_ref()
            .take(limit)
            .map(|(key, value)| Ok((codec::serial(key)?, value)))
            .collect::<ContentResult<Vec<_>>>()?;
        self.seen = self
            .seen
            .checked_add(records.len() as u64)
            .ok_or(ContentError::LengthOverflow)?;
        if self.seen > self.written || (records.is_empty() && self.seen != self.written) {
            return Err(ContentError::InvalidRecord(self.refusal));
        }
        Ok(records)
    }
}
/// The records of `kind` after `after` in key order, at most 64 of them, and
/// whether the kind ends there: one job where the provider pages its records,
/// else one for the keys and one for their values.
fn page_after(
    state: &SerialState<'_>,
    kind: u32,
    after: Option<[u8; 32]>,
) -> ContentResult<IndexedRecordPage> {
    let refused = || ContentError::InvalidRecord("filesystem backing record page");
    if let Some((page, last)) = state.entries_after(kind, after)? {
        if page.len() > 64 || (page.is_empty() && !last) {
            return Err(refused());
        }
        let mut previous = after;
        for (key, _) in &page {
            if previous.is_some_and(|previous| previous >= *key) {
                return Err(ContentError::NonCanonicalOrdering);
            }
            previous = Some(*key);
        }
        return Ok((page, last));
    }
    let keys = state.keys_after(kind, after)?;
    let last = keys.len() < 64;
    if keys.is_empty() {
        return Ok((Vec::new(), last));
    }
    let asked = keys
        .iter()
        .map(|key| crate::ConstructionRecordKey { kind, key: *key })
        .collect::<Vec<_>>();
    let page = keys
        .into_iter()
        .zip(state.read_keys(&asked)?)
        .map(|(key, value)| Ok((key, value.ok_or_else(refused)?)))
        .collect::<ContentResult<Vec<_>>>()?;
    Ok((page, last))
}
