//! Questions about several captured files, answered with one statement: which of
//! them have content of their own, and the complete bytes of small ones.
use super::runs::JOB_ROWS;
use crate::{
    db::{integer, unsigned},
    sql, CapturedReader, InodeKind, Overlay, OverlayError, OverlayResult, StatementKind, PAGE_ROWS,
    READ_WINDOW, RECORD_ROWS,
};
use rusqlite::types::ValueRef;
use std::ops::ControlFlow;

/// What the rows of one file gave so far.
enum Held {
    /// The bytes from the start of the file, without a gap.
    Bytes(Vec<u8>),
    /// A row that only `captured_runs` can place.
    Other,
}

impl Overlay {
    /// Whether each captured file has content of its own: a data row, live or
    /// not, a reference piece, or a size past what it inherits. False says that
    /// each of its bytes is the lower view's at the same offset.
    ///
    /// The serials ascend and are at most [`RECORD_ROWS`]; the statement looks at
    /// as many inode rows from the first of them on, so a file further behind
    /// counts as written. `None` when the reader's generation is not the only
    /// one that can hold a layer of a file.
    pub fn captured_written_files(
        &self,
        reader: CapturedReader,
        serials: &[u64],
    ) -> OverlayResult<Option<Vec<bool>>> {
        self.check_captured_reader(reader)?;
        if serials.len() > RECORD_ROWS || !serials.windows(2).all(|two| two[0] < two[1]) {
            return Err(OverlayError::Invalid("captured written files"));
        }
        let generation = reader.capture().generation.number();
        if reader.installed.checked_add(1) != Some(generation) {
            return Ok(None);
        }
        let mut written = vec![true; serials.len()];
        if let (Some(first), Some(last)) = (serials.first(), serials.last()) {
            let rows = self.query(
                StatementKind::Capture,
                sql::CAPTURED_WRITTEN_FILES,
                &[&generation, &integer(*first)?, &integer(*last)?],
                24,
                |row| Ok((unsigned(row, 0)?, row.get::<_, bool>(1)?)),
            )?;
            for (serial, own) in rows {
                if let Ok(at) = serials.binary_search(&serial) {
                    written[at] = own;
                }
            }
        }
        Ok(Some(written))
    }
    /// The complete bytes of captured files, named by serial and size in serial
    /// order: at most [`PAGE_ROWS`] files and one [`READ_WINDOW`] of bytes, which
    /// is what one job of `captured_runs` holds. `None` leaves a file to
    /// `captured_runs`: one with a hole, a validity mask, a reference piece, a
    /// row from before a cut, or a second retained layer.
    ///
    /// The files are read with one statement over the rows of their serials. The
    /// rows of a file between two of them are passed over, and the statement
    /// ends after `JOB_ROWS` rows: a file whose rows it did not all see is one
    /// more that is left to `captured_runs`.
    pub fn captured_small_files(
        &self,
        reader: CapturedReader,
        files: &[(u64, u64)],
    ) -> OverlayResult<Vec<Option<Vec<u8>>>> {
        self.check_captured_reader(reader)?;
        let bytes = files
            .iter()
            .try_fold(0_u64, |bytes, (_, size)| bytes.checked_add(*size));
        if files.len() > PAGE_ROWS
            || bytes.is_none_or(|bytes| bytes > READ_WINDOW as u64)
            || !files.windows(2).all(|two| two[0].0 < two[1].0)
        {
            return Err(OverlayError::Invalid("captured small files"));
        }
        let generation = reader.capture().generation.number();
        let (Some(first), Some(last)) = (files.first(), files.last()) else {
            return Ok(Vec::new());
        };
        // Any other retained generation can hold a second layer of a file.
        if reader.installed.checked_add(1) != Some(generation) {
            return Ok(vec![None; files.len()]);
        }
        let mut held: Vec<_> = files.iter().map(|_| Held::Bytes(Vec::new())).collect();
        let (mut rows, mut seen) = (0, files.len());
        self.query_until(
            StatementKind::Payload,
            sql::CAPTURED_SMALL_FILES,
            &[&generation, &integer(first.0)?, &integer(last.0)?],
            24,
            |row| {
                let serial = unsigned(row, 0)?;
                let at = files.partition_point(|file| file.0 < serial);
                rows += 1;
                if rows > JOB_ROWS {
                    seen = at;
                    return Ok(ControlFlow::Break(()));
                }
                if files.get(at).is_some_and(|file| file.0 == serial) {
                    if let Held::Bytes(bytes) = &mut held[at] {
                        if !add_row(row, files[at].1, bytes)? {
                            held[at] = Held::Other;
                        }
                    }
                }
                Ok(ControlFlow::Continue(()))
            },
        )?;
        let mut copied = 0;
        let files = files.iter().zip(held).enumerate();
        let files = files
            .map(|(at, ((_, size), held))| match held {
                Held::Bytes(bytes) if at < seen && bytes.len() as u64 == *size => {
                    copied += *size;
                    Some(bytes)
                }
                _ => None,
            })
            .collect();
        let mut observed = self.payload_work.get();
        observed.read_local_copy_bytes = observed.read_local_copy_bytes.saturating_add(copied);
        self.payload_work.set(observed);
        Ok(files)
    }
}

/// Adds one row to the bytes of its file of `size` bytes. False for a row that
/// does not simply go on where the bytes end.
fn add_row(row: &rusqlite::Row<'_>, size: u64, bytes: &mut Vec<u8>) -> rusqlite::Result<bool> {
    let (ValueRef::Blob(data), ValueRef::Null) = (row.get_ref(3)?, row.get_ref(4)?) else {
        return Ok(false);
    };
    let live = row.get::<_, i64>(2)? == row.get::<_, i64>(5)?;
    let file = row.get::<_, i64>(6)? == InodeKind::File as i64;
    let linked = row.get::<_, i64>(7)? != 0;
    let referenced = row.get::<_, i64>(9)? != 0;
    let end = bytes.len() as u64 + data.len() as u64;
    if !live
        || !file
        || !linked
        || referenced
        || unsigned(row, 8)? != size
        || unsigned(row, 1)? != bytes.len() as u64
        || end > size
    {
        return Ok(false);
    }
    if bytes.is_empty() {
        bytes.reserve_exact(size as usize);
    }
    bytes.extend_from_slice(data);
    Ok(true)
}
