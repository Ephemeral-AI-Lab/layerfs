//! Count a saved tree and retain its changed listings for the binding walk.
use super::CommitError;
use layerfs_content::compare::ChangedDirectories;
use layerfs_content::filesystem::construction::statistics::logical_size_and_directories;
use layerfs_content::filesystem::FilesystemRootId;
use layerfs_content::{ContentError, ContentResult, ObjectId};
use layerfs_storage::Reader;

/// The base size and both roots must describe the same comparison. Content
/// falls back to streaming the difference if the directory list overflows.
pub(crate) fn between(
    reader: &Reader<'_>,
    before: FilesystemRootId,
    after: FilesystemRootId,
    known: u64,
) -> Result<(u64, ChangedDirectories), CommitError> {
    let mut directories = ChangedDirectories::default();
    let size = with_file_lengths(reader, |lengths| {
        logical_size_and_directories(
            reader,
            before,
            after,
            known,
            lengths,
            Some(&mut directories),
        )
    })?;
    Ok((size, directories))
}

/// Keep the Storage cause across Content's callback boundary, including
/// when the Workspace already captured the changes during construction.
pub(crate) fn with_file_lengths<T>(
    reader: &Reader<'_>,
    count: impl FnOnce(&mut dyn FnMut(&[ObjectId]) -> ContentResult<Vec<u64>>) -> ContentResult<T>,
) -> Result<T, CommitError> {
    let mut refused = None;
    let counted = count(&mut |roots| {
        reader.file_lengths(roots).map_err(|error| {
            refused = Some(error);
            ContentError::OutputRejected
        })
    });
    counted.map_err(|error| match refused {
        Some(cause) => CommitError::Storage(cause),
        None => error.into(),
    })
}
