//! Map the common write-once object contract to the PostgreSQL read port.
use super::*;
use crate::object_store::{s3, ImmutableStore, ObjectStoreError};

pub(super) fn connect(c: &HybridBlobConfig) -> std::result::Result<ImmutableStore, BackendError> {
    ImmutableStore::connect(s3(
        &c.bucket,
        &c.prefix,
        &c.endpoint,
        &c.region,
        &c.access,
        &c.secret,
    ))
    .map_err(|_| BackendError::Rejected)
}

fn error(e: ObjectStoreError) -> PersistenceError {
    match e {
        ObjectStoreError::Missing => PersistenceError::Missing,
        ObjectStoreError::Invalid | ObjectStoreError::Integrity => PersistenceError::Malformed,
        _ => PersistenceError::BackendUnavailable,
    }
}

impl ExternalPackStore for ImmutableStore {
    fn put(&self, key: &str, bytes: &[u8], deadline: Instant) -> Result<()> {
        self.put(key, bytes, deadline).map_err(error)
    }
    fn get(&self, key: &str, range: Option<Range<usize>>, length: usize) -> Result<Vec<u8>> {
        match range {
            None => self.get(key),
            Some(span) => self.range(key, span, length),
        }
        .map_err(error)
    }
    fn delete(&self, key: &str) -> Result<()> {
        self.delete(key).map_err(error)
    }
}
