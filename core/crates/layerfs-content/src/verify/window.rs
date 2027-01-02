//! One-ID provider windows with the caller's actual demand timing.

use layerfs_telemetry::timer::{Active, TimingScope};

use crate::error::ContentResult;
use crate::object::{single_reply, AuthenticatedObjects, ObjectId};

pub(super) struct Reader<'a, 'b> {
    provider: &'a dyn AuthenticatedObjects,
    scope: &'a TimingScope<'b, Active>,
}

impl<'a, 'b> Reader<'a, 'b> {
    pub(super) fn new(
        provider: &'a dyn AuthenticatedObjects,
        scope: &'a TimingScope<'b, Active>,
    ) -> Self {
        Self { provider, scope }
    }
}

impl AuthenticatedObjects for Reader<'_, '_> {
    fn cached_chunk_payload_len(&self, id: ObjectId) -> Option<usize> {
        self.provider.cached_chunk_payload_len(id)
    }

    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let mut result = Vec::with_capacity(ids.len());
        for id in ids {
            let values = self.provider.read_canonical_batch_scoped(
                std::slice::from_ref(id),
                self.scope.child("content.context.read"),
            )?;
            result.push(single_reply(values)?);
        }
        Ok(result)
    }
}
