//! Exact bounded raw-record deletion after the last operation owner releases.
use crate::{
    db::unsigned,
    reclaim::{garbage::at, Item, PAGE},
    sql, Overlay, OverlayResult, StatementKind, OPERATION_RECORD_BYTES,
};

/// A record beside its operation: file scope, kind and key.
type Key = (Vec<u8>, i64, Vec<u8>);

impl Overlay {
    /// Deletes a page of the records of an ended operation with one
    /// statement, and the item with the last of them. The page ends before
    /// the first record that is one too many or does not fit: only that key
    /// is read, of the others only how wide their value is.
    ///
    /// When it leaves some, the next step looks whether all of them go at once
    /// (`Self::drop_records`).
    pub(crate) fn clean_operation_record(&self, item: &Item) -> OverlayResult<(u64, u64, bool)> {
        let kind = StatementKind::Reclaim;
        let operation = item.resource;
        if item.aux == at::LOOK {
            if let Some(count) = self.drop_records(operation)? {
                self.finish_item(item)?;
                return Ok((count, 0, true));
            }
            self.advance_item(item, 0, 0, at::PAGES, &[])?;
        }
        let (mut count, mut bytes) = (0, 0);
        let mut next: Option<Key> = None;
        self.query(
            kind,
            sql::INDEXED_OPERATION_RECORD_RECLAIM_OPERATION,
            &[&operation],
            16,
            |r| {
                if next.is_none() {
                    let size = unsigned(r, 3)?;
                    if count == PAGE.rows as u64 || bytes + size > OPERATION_RECORD_BYTES as u64 {
                        next = Some((r.get(0)?, r.get(1)?, r.get(2)?));
                    } else {
                        count += 1;
                        bytes += size;
                    }
                }
                Ok(())
            },
        )?;
        if let Some((file_scope, record, key)) = &next {
            self.execute(
                kind,
                sql::INDEXED_OPERATION_RECORD_DELETE_OPERATION,
                &[&operation, file_scope, record, key],
                32 + (file_scope.len() + key.len()) as u64,
            )?;
            if item.aux == at::START {
                self.advance_item(item, 0, 0, at::LOOK, &[])?;
            }
            return Ok((count, bytes, false));
        }
        if count != 0 {
            let all = sql::INDEXED_OPERATION_RECORD_DELETE_REST;
            self.execute(kind, all, &[&operation], 16)?;
        }
        self.finish_item(item)?;
        Ok((count, bytes, true))
    }
}
