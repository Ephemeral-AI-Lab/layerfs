//! The producer owns the private namespace index and at most one file index.
use layerfs_content::IndexedEditBacking;

/// Maximum capacity of a single captured value.
pub(super) const VALUE_BYTES: usize = 65_536;

/// Private to one construction attempt. Scope zero is the namespace.
/// Other scopes are changed file serials, visited one at a time.
pub trait CommitNotes {
    fn records(&mut self, file_scope: u64) -> &mut dyn IndexedEditBacking;
    fn finish_file(&mut self);
}
