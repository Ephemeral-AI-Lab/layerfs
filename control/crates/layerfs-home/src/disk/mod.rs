//! The home, the control center (H §7.8): `layerfs.json`, `layerfs.lock`,
//! `machine/`, `store/`, `backup/`, `secret/`, `trace/` and `log/`. Only host
//! processes read or write it; guests never see it (§7.7).
mod capacity;
#[cfg(windows)]
pub(crate) mod windows;

/// Validate the whole Windows name and keep its existing parent chain
/// open without delete sharing. Never create a parent on this path.
#[cfg(windows)]
pub fn pin_runtime_parents(path: &std::path::Path) -> std::io::Result<Vec<std::fs::File>> {
    windows::parents(path, false)
}
pub use capacity::{filesystem, filesystem_available, Filesystem};
pub mod guest;
pub mod layout;
pub(crate) mod native_names;
pub mod paths;
pub mod root;

pub use crate::log::lines::{log_kept, log_line, log_swept};
pub use crate::record::file::{
    now_ms, private_dir, read_record, traversable, versioned, with_field, write_entity,
    write_record, RECORD_VERSION,
};
pub use layout::{detect, ensure, open, opened, HomeFile, Layout, LAYOUT_VERSION};
