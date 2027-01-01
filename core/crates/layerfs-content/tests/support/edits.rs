//! In-memory [`EditSequence`] and [`IndexedEditSource`] fixtures for external
//! tests, and [`apply_edits`]: one known edit of a stored root.
//!
//! `layerfs_content` deliberately ships no resident-first convenience sequence:
//! a caller that must replay a bounded spool supplies its own implementation of
//! the two traits. These two types are that caller for tests, and they keep the
//! validation the retired convenience type performed so the malformed-stream
//! assertions in `edit_*` tests still exercise a real check.

use layerfs_content::{
    apply_indexed_edits_view, AuthenticatedObjects, ConstructedFile, ConstructionCapacities,
    ConstructionPolicy, ContentError, ContentResult, Edit, EditSequence, FileRun, FileView,
    FinalizedConsumer, IndexedEditRequest, IndexedEditSource, ObjectId,
};
use layerfs_telemetry::timer::TimingScope;

/// One known edit of the file stored at `root`.
pub struct EditRequest<'a> {
    pub root: ObjectId,
    pub edits: &'a dyn EditSequence,
    pub source: &'a dyn IndexedEditSource,
}

/// Opens the stored base and applies the edit through the product's one route,
/// as its callers do: they hold the view already.
pub fn apply_edits(
    policy: ConstructionPolicy,
    capacities: &ConstructionCapacities,
    reader: &dyn AuthenticatedObjects,
    request: EditRequest<'_>,
    consumer: &mut dyn FinalizedConsumer,
    scope: TimingScope<'_>,
) -> ContentResult<ConstructedFile> {
    scope.run(|edit| {
        let view = FileView::open(reader, request.root, edit.child("edit.base"))?;
        let request = IndexedEditRequest {
            view: &view,
            edits: request.edits,
            source: request.source,
        };
        let scope = edit.child("edit.apply");
        apply_indexed_edits_view(policy, capacities, reader, request, consumer, scope)
    })
}

/// One validated ordered stream held as fixed records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Edits {
    edits: Vec<Edit>,
    base_len: u64,
    final_len: u64,
}

impl Edits {
    /// Validates `edits` against `base_len` and accumulates the final length.
    pub fn new(base_len: u64, edits: Vec<Edit>) -> ContentResult<Self> {
        let mut length = base_len;
        let mut previous_end = 0_u64;
        for edit in &edits {
            if edit.start() > edit.end() {
                return Err(ContentError::InvalidEdit {
                    what: "inverted range",
                });
            }
            if edit.end() > length {
                return Err(ContentError::InvalidEdit {
                    what: "range beyond current result",
                });
            }
            // Edits are applied in order and never overlap. Adjacent edits stay
            // separate: merging them would change chunk boundaries and therefore
            // the exact result root.
            if edit.start() < previous_end {
                return Err(ContentError::InvalidEdit {
                    what: "range inside an earlier replacement",
                });
            }
            length = edit.apply_len(length)?;
            previous_end = edit
                .start()
                .checked_add(edit.replacement_len())
                .ok_or(ContentError::LengthOverflow)?;
        }
        Ok(Self {
            edits,
            base_len,
            final_len: length,
        })
    }

    /// Accumulated logical length of the result.
    pub const fn final_len(&self) -> u64 {
        self.final_len
    }

    /// Logical length the stream was validated against.
    pub const fn base_len(&self) -> u64 {
        self.base_len
    }

    /// Number of edits.
    pub fn len(&self) -> usize {
        self.edits.len()
    }

    /// The edits in order.
    pub fn edits(&self) -> &[Edit] {
        &self.edits
    }
}

impl EditSequence for Edits {
    fn base_len(&self) -> u64 {
        self.base_len
    }
    fn final_len(&self) -> u64 {
        self.final_len
    }
    fn len(&self) -> usize {
        self.edits.len()
    }
    fn edit_at(&self, index: usize) -> ContentResult<Edit> {
        self.edits
            .get(index)
            .copied()
            .ok_or(ContentError::InvalidEdit { what: "edit index" })
    }
}

/// In-memory [`IndexedEditSource`] for callers that already hold the replacement bytes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Parts {
    parts: Vec<Vec<u8>>,
}

impl Parts {
    /// Empty source.
    pub fn new() -> Self {
        Self { parts: Vec::new() }
    }

    /// Appends one replacement and returns its index.
    pub fn push(&mut self, bytes: Vec<u8>) -> usize {
        self.parts.push(bytes);
        self.parts.len() - 1
    }

    /// Reads replacement `index` from `offset` into `buffer`.
    pub fn read_at(&self, index: usize, offset: u64, buffer: &mut [u8]) -> ContentResult<usize> {
        let part = self.parts.get(index).ok_or(ContentError::InvalidEdit {
            what: "replacement index",
        })?;
        let start = usize::try_from(offset).map_err(|_| ContentError::LengthOverflow)?;
        if start > part.len() {
            return Err(ContentError::InvalidEdit {
                what: "replacement offset",
            });
        }
        let available = &part[start..];
        let count = available.len().min(buffer.len());
        buffer[..count].copy_from_slice(&available[..count]);
        Ok(count)
    }
}

impl IndexedEditSource for Parts {
    fn replacement_len(&self, index: usize) -> ContentResult<u64> {
        Ok(self.parts.get(index).map_or(0, |part| part.len() as u64))
    }

    fn read_run_at(&self, index: usize, offset: u64, output: &mut [u8]) -> ContentResult<FileRun> {
        Ok(match self.read_at(index, offset, output)? {
            0 => FileRun::End,
            count => FileRun::Data(count),
        })
    }
}
