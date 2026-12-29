//! Forward cursor over a stored chunked mapping, one extent at a time.
//!
//! The cursor visits the extents of one committed file in logical order on a
//! [`MappingWalk`] that reads one page per call. A mapping page is read when the
//! walk reaches it and dropped when the walk leaves it, so a pass holds one
//! decoded leaf and the pending entries of one page per level, never the mapping
//! and never a payload byte. A subtree that ends at or before the offset the
//! caller asks for is skipped without reading its page.

use layerfs_telemetry::timer::{Active, TimingScope};

use crate::error::ContentResult;
use crate::file::mapping::node::FileState;
use crate::file::mapping::walk::{MappingWalk, SinglePage};
use crate::object::{AuthenticatedObjects, ObjectId};

/// One extent of a committed file: `length` bytes at `offset` are the bytes
/// of chunk `chunk` from `chunk_offset`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Extent {
    /// Logical offset of the extent's first byte.
    pub offset: u64,
    /// Logical bytes the extent supplies.
    pub length: u32,
    /// Identity of the chunk object the bytes are read from.
    pub chunk: ObjectId,
    /// Offset of the extent's first byte inside that chunk's payload. An
    /// extent is its whole chunk only when this is zero and `length` is the
    /// payload's length; the mapping does not record the latter, so bytes
    /// that hash to `chunk` are the only proof.
    pub chunk_offset: u32,
}

/// Forward cursor over the extents of one committed chunked file.
pub struct ExtentCursor {
    state: FileState,
    walk: MappingWalk,
    start: u64,
    pages: u64,
}

impl ExtentCursor {
    /// A cursor at the first extent of `state`'s file. Reads nothing.
    pub fn new(state: FileState) -> Self {
        Self {
            state,
            walk: MappingWalk::new(state),
            start: 0,
            pages: 0,
        }
    }

    /// Repositions the cursor at the extent that holds `offset`; the next
    /// extent returned is that one. Reads nothing: the pages on the path are
    /// read by the next call, one per level.
    pub fn seek(&mut self, offset: u64) {
        self.walk = MappingWalk::new(self.state);
        self.start = offset;
    }

    /// The next extent in logical order, or none at the end of the file.
    pub fn next(
        &mut self,
        reader: &dyn AuthenticatedObjects,
        scope: &TimingScope<'_, Active>,
    ) -> ContentResult<Option<Extent>> {
        loop {
            let pages = &mut self.pages;
            let found = self.walk.next(
                self.start,
                u64::MAX,
                &mut SinglePage(|id, _| {
                    *pages += 1;
                    reader.read_canonical_shared_scoped(id, scope.child("mapping.extents"))
                }),
            )?;
            let Some((from, to, slice)) = found else {
                return Ok(None);
            };
            // Extents of the sought leaf that end at or before the offset.
            if to <= self.start {
                continue;
            }
            return Ok(Some(Extent {
                offset: from,
                length: slice.logical_length(),
                chunk: slice.payload_object_id(),
                chunk_offset: slice.source_offset(),
            }));
        }
    }

    /// Mapping pages this cursor has read.
    pub const fn pages(&self) -> u64 {
        self.pages
    }
}
