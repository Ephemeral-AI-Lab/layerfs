//! A Store file's history heads digest (#506 E2): the sha256 of the sorted
//! heads lines Persistence reads (`layerfs_persistence::read_heads`), one
//! line each followed by a newline. It changes exactly when history a pull
//! would bring changes, or a project hides a path, and is equal on two
//! machines with the same history. Push records it from its snapshot and as
//! the copy's `layerfs-heads` metadata; pull and clone record it from the
//! downloaded file.
use crate::backup::bucket::pieces;
use std::path::Path;

/// Metadata key of a pushed copy's heads digest (lowercase hex).
pub const HEADS: &str = "layerfs-heads";

/// The heads digest of the Store file at `path`, read on a connection of
/// its own that is closed before this returns.
pub fn heads(path: &Path) -> Result<[u8; 32], String> {
    Ok(digest_of(
        layerfs_persistence::read_heads(path).map_err(|error| said(path, &error))?,
    ))
}

/// [`heads`] borrowing an already held Store X guard.
pub(crate) fn heads_under(
    path: &Path,
    store_x: &std::sync::Arc<layerfs_persistence::Lifetime>,
) -> Result<[u8; 32], String> {
    Ok(digest_of(
        layerfs_persistence::read_heads_under(path, store_x).map_err(|e| said(path, &e))?,
    ))
}

fn said(path: &Path, error: &layerfs_storage::port::PersistenceError) -> String {
    let said = crate::words::persistence(error);
    format!("reading the heads of {}: {said}", path.display())
}

fn digest_of(lines: Vec<String>) -> [u8; 32] {
    let mut text = String::new();
    for line in lines {
        text.push_str(&line);
        text.push('\n');
    }
    pieces::sha256(text.as_bytes())
}
