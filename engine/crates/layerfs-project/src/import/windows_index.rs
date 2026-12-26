//! Import .git/index byte-for-byte on Windows. No rewriting of Unix stat hints.
/// Windows preserves the original Git index without projecting Unix user IDs.
#[derive(Clone, Copy, Debug, Default)]
pub struct CommandUser;
pub(crate) struct GitIndexes;
pub(crate) struct Written {
    pub position: u64,
    pub root: layerfs_content::ObjectId,
    pub mtime_seconds: i64,
    pub mtime_nanoseconds: u32,
}
