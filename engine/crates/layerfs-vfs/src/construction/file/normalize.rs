//! Coalesced final changes, never chronological mutation replay or an edit Vec.
use super::{
    context,
    edges::Edges,
    owner::Facts,
    scan::Scan,
    script::Script,
    state::{change, encode, key, Shared, CONTEXT, EDITS, RECORD_EDITS},
};
use crate::{BaseView, OverlayCapturedRuns, OverlayOperationRecords};
use layerfs_content::{
    ContentError, ContentResult, Edit, EditRecordChange, EditRecordExpected, FileView,
};
use std::cell::Cell;

/// The edits of the next record. A full record is written at once, by a
/// guarded job of its own, so fewer than a full record's edits remain when the
/// plan ends: they and the sealing context change are one job.
struct Writer {
    edits: Vec<Edit>,
    count: usize,
}
impl Writer {
    /// The change that writes the edits gathered as one record, whose key is
    /// the number of the first of them.
    fn record(&mut self) -> ContentResult<EditRecordChange> {
        let first = u64::try_from(self.count - self.edits.len())
            .map_err(|_| ContentError::LengthOverflow)?;
        let record = change(EDITS, first, encode(&self.edits));
        self.edits.clear();
        Ok(record)
    }
    /// Seals the opened context in the job of the last edits: the context
    /// key sorts before every edit key.
    fn seal<P: OverlayOperationRecords + ?Sized>(
        mut self,
        shared: &Shared<'_, P>,
        initial: Vec<u8>,
        sealed: Vec<u8>,
    ) -> ContentResult<()> {
        let mut changes = vec![EditRecordChange {
            key: key(CONTEXT, 0),
            expected: EditRecordExpected::ExactBytes(initial),
            value: Some(sealed),
        }];
        if !self.edits.is_empty() {
            changes.push(self.record()?);
        }
        shared.borrow_mut().apply(changes)
    }
    fn push<P: OverlayOperationRecords + ?Sized>(
        &mut self,
        shared: &Shared<'_, P>,
        edit: Edit,
    ) -> ContentResult<()> {
        self.edits.push(edit);
        self.count = self
            .count
            .checked_add(1)
            .ok_or(ContentError::LengthOverflow)?;
        if self.edits.len() == RECORD_EDITS {
            let record = self.record()?;
            shared.borrow_mut().apply(vec![record])?;
        }
        Ok(())
    }
}
pub(super) fn prepare<'a, P: OverlayCapturedRuns + OverlayOperationRecords + ?Sized>(
    provider: &'a P,
    shared: &Shared<'a, P>,
    facts: Facts,
    base: Option<&BaseView>,
    file: Option<&FileView>,
) -> ContentResult<(usize, Vec<u8>)> {
    let initial = context::encode(facts, 0, None)?;
    shared
        .borrow_mut()
        .apply(vec![change(CONTEXT, 0, initial.clone())])?;
    let mut scan = Scan::shapes(
        facts.reader,
        facts.serial,
        facts.final_size,
        facts.base_size,
    )?;
    let mut writer = Writer {
        edits: Vec::with_capacity(RECORD_EDITS),
        count: 0,
    };
    let mut script = Script::new(facts.file_root.map(|root| root.to_bytes()), facts.base_size);
    let scripted = Cell::new(false);
    let mut edges = Edges::new(provider, shared, facts, base, file);
    let mut emit = |edit| match edges.trim(edit, scripted.get())? {
        Some(edit) => writer.push(shared, edit),
        None => Ok(()),
    };
    let mut at = 0;
    let surviving = facts.base_size.min(facts.final_size);
    // In a file without pieces, bytes beyond the surviving base are one
    // trailing insert whatever they hold; the construction source reads them
    // once and rejects an inherited one there, so this pass does not visit
    // them. A file with pieces is visited to its end: a piece there may name
    // base bytes that an earlier edit has not consumed.
    let mut limit = surviving;
    while at < limit {
        let span = scan.span(provider, shared, at, true)?;
        if scan.referenced() {
            scripted.set(true);
            limit = facts.final_size;
        }
        let end = span.end.min(limit);
        if end <= at {
            return Err(ContentError::InvalidRecord(
                "captured normalization progress",
            ));
        }
        script.span(end - at, span.origin, &mut emit)?;
        at = end;
    }
    let scripted = scan.referenced();
    if !scripted {
        script.overwrite(&mut emit)?;
    }
    script.finish(facts.final_size, &mut emit)?;
    let count = writer.count;
    let sealed = context::encode(facts, count, Some(scripted))?;
    writer.seal(shared, initial, sealed.clone())?;
    shared.borrow_mut().work.normalized_edits =
        u64::try_from(count).map_err(|_| ContentError::LengthOverflow)?;
    Ok((count, sealed))
}
