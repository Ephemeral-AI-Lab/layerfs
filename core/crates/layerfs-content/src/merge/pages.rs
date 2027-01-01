//! The tree pages one merge decoded, kept until it ends.
//!
//! Every look-up of a name or a serial descends from its tree's root, and a
//! merge looks up many on three trees. A provider that keeps no decoded pages,
//! such as a Save, would copy and decode the same upper pages each time.

use std::sync::Arc;

use layerfs_telemetry::timer::TimingScope;

use crate::error::ContentResult;
use crate::filesystem::tree::pages::decoded::DecodedPages;
use crate::object::{AuthenticatedObjects, ObjectId};

/// Charged bytes of decoded tree pages one merge keeps.
const MERGE_PAGE_BYTES: usize = 1024 * 1024;

/// A merge's reader: what it does not keep `source` reads, demand by demand.
pub(super) struct MergePages<'a> {
    source: &'a dyn AuthenticatedObjects,
    decoded: DecodedPages,
}

impl<'a> MergePages<'a> {
    pub(super) fn new(source: &'a dyn AuthenticatedObjects) -> Self {
        Self {
            source,
            decoded: DecodedPages::new(MERGE_PAGE_BYTES),
        }
    }
}

impl AuthenticatedObjects for MergePages<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.source.read_canonical_batch(ids)
    }

    fn read_canonical_batch_scoped(
        &self,
        ids: &[ObjectId],
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.source.read_canonical_batch_scoped(ids, scope)
    }

    fn read_canonical_shared_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Arc<Vec<u8>>>> {
        self.source.read_canonical_shared_batch(ids)
    }

    fn read_canonical_batch_within(
        &self,
        ids: &[ObjectId],
        bytes: usize,
        scope: TimingScope<'_>,
    ) -> ContentResult<Vec<Vec<u8>>> {
        self.source.read_canonical_batch_within(ids, bytes, scope)
    }

    fn cached_canonical_batch(
        &self,
        ids: &[ObjectId],
        bytes: usize,
    ) -> ContentResult<Vec<Option<Vec<u8>>>> {
        self.source.cached_canonical_batch(ids, bytes)
    }

    fn canonical_lengths(&self, ids: &[ObjectId]) -> ContentResult<Option<Vec<usize>>> {
        self.source.canonical_lengths(ids)
    }

    fn prelocate(&self, ids: &[ObjectId]) -> ContentResult<()> {
        self.source.prelocate(ids)
    }

    fn decoded_pages(&self) -> Option<&DecodedPages> {
        self.source.decoded_pages().or(Some(&self.decoded))
    }
}
