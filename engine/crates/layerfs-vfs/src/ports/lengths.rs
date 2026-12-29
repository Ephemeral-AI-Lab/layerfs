//! Owning authenticated length facts.
use crate::WorkspaceResult;
/// Owning authorized Store metadata, distinct from a payload-integrity assertion.
/// This port retains exact errors and serves one bounded immutable file fact.
pub trait FileLengths {
    fn file_length(&self, id: layerfs_content::ObjectId) -> WorkspaceResult<u64>;
    /// Only the requested file is required. A grouped provider can distinguish
    /// individual sibling failures (None) from a failure of the entire demand.
    /// Without that support, issue only the point read the caller needs.
    fn sibling_lengths(
        &self,
        ids: &[layerfs_content::ObjectId],
        requested: layerfs_content::ObjectId,
    ) -> WorkspaceResult<Vec<Option<u64>>> {
        ids.iter()
            .map(|&id| {
                if id == requested {
                    self.file_length(id).map(Some)
                } else {
                    Ok(None)
                }
            })
            .collect()
    }
    /// The lengths of `ids`, in order. A provider that can answer several in
    /// one demand overrides this; the default asks one at a time.
    fn file_lengths(&self, ids: &[layerfs_content::ObjectId]) -> WorkspaceResult<Vec<u64>> {
        ids.iter().map(|id| self.file_length(*id)).collect()
    }
}
