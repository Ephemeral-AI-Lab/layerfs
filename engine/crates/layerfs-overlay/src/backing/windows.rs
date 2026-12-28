//! Windows holds the parent and the new file without delete sharing.
//! Only use a private local scratch directory, as for the SQLite open by path.
use crate::{OverlayError, OverlayResult};
use std::{
    fs::{self, File, OpenOptions},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, Prefix},
};

const SHARE_READ_WRITE: u32 = 0x1 | 0x2;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const REPARSE_POINT: u32 = 0x400;

fn parent(path: &Path) -> OverlayResult<&Path> {
    let mut components = path.components();
    let disk = matches!(components.next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)));
    if !disk || !path.is_absolute() || path.file_name().is_none() {
        return Err(OverlayError::Invalid("absolute Overlay file on a drive"));
    }
    for part in components {
        match part {
            Component::RootDir => {}
            Component::Normal(name) if !name.encode_wide().any(|c| c == b':' as u16) => {}
            _ => return Err(OverlayError::Invalid("Overlay path component")),
        }
    }
    let parent = path
        .parent()
        .ok_or(OverlayError::Invalid("Overlay parent"))?;
    for dir in parent.ancestors() {
        let attrs = fs::symlink_metadata(dir)?;
        if !attrs.is_dir() || attrs.file_attributes() & REPARSE_POINT != 0 {
            return Err(OverlayError::Invalid("Overlay directory"));
        }
    }
    Ok(parent)
}

pub(super) fn prepare(path: &Path, options: &mut OpenOptions) -> OverlayResult<File> {
    let folder = OpenOptions::new()
        .read(true)
        .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
        .share_mode(SHARE_READ_WRITE)
        .open(parent(path)?)?;
    let attrs = folder.metadata()?;
    if !attrs.is_dir() || attrs.file_attributes() & REPARSE_POINT != 0 {
        return Err(OverlayError::Invalid("Overlay parent handle"));
    }
    options
        .share_mode(SHARE_READ_WRITE)
        .custom_flags(OPEN_REPARSE_POINT);
    Ok(folder)
}

pub(super) fn template(path: &Path) -> OverlayResult<File> {
    parent(path)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_REPARSE_POINT)
        .share_mode(SHARE_READ_WRITE)
        .open(path)?;
    check(&file, path)?;
    Ok(file)
}

// The non-delete-sharing handles pin the names. Creation time alone is not a
// file ID and must never authorize cleanup. This check grants no unlink right.
pub(super) fn check(file: &File, path: &Path) -> OverlayResult<u64> {
    let held = file.metadata()?;
    let named = fs::symlink_metadata(path)?;
    if !held.is_file()
        || !named.is_file()
        || (held.file_attributes() | named.file_attributes()) & REPARSE_POINT != 0
        || held.creation_time() != named.creation_time()
    {
        return Err(OverlayError::Invalid("Overlay file or path changed"));
    }
    Ok(held.len())
}
