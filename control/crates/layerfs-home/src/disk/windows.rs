//! Windows home files live below a private, caller-provisioned directory.
//! Keep the containing folders open without delete sharing while resolving
//! children. Never follow a junction or open a named stream as a record.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, Prefix},
};

const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const REPARSE_POINT: u32 = 0x400;
const READ_WRITE: u32 = 1 | 2;
const DELETE: u32 = 4;

fn invalid() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidInput,
        "expected an absolute Windows drive path without aliases or reparse points",
    )
}

fn validate(path: &Path) -> io::Result<()> {
    let mut parts = path.components();
    if !matches!(parts.next(), Some(Component::Prefix(p))
        if matches!(p.kind(),Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || !matches!(parts.next(), Some(Component::RootDir))
    {
        return Err(invalid());
    }
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        let text = name.to_str().ok_or_else(invalid)?;
        let stem = text
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        let device = matches!(
            stem.as_str(),
            "AUX" | "PRN" | "NUL" | "CON" | "CONIN$" | "CONOUT$"
        ) || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            });
        if device
            || text.ends_with(['.', ' '])
            || text
                .chars()
                .any(|c| c.is_control() || r#":/\*?"<>|"#.contains(c))
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn regular(meta: &fs::Metadata) -> io::Result<()> {
    if !meta.is_file() || meta.file_attributes() & REPARSE_POINT != 0 {
        return Err(invalid());
    }
    Ok(())
}

/// Hold each ancestor starting with the volume root. Missing directories
/// are created individually below an already checked parent.
pub(crate) fn folders(dir: &Path, create: bool) -> io::Result<Vec<File>> {
    validate(dir)?;
    let chain: Vec<_> = dir.ancestors().collect();
    let mut held = Vec::with_capacity(chain.len());
    for part in chain.into_iter().rev() {
        if create && part.parent().is_some() {
            match fs::symlink_metadata(part) {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => fs::create_dir(part)?,
                Err(e) => return Err(e),
            }
        }
        let folder = OpenOptions::new()
            .read(true)
            .share_mode(READ_WRITE)
            .custom_flags(OPEN_REPARSE_POINT | BACKUP_SEMANTICS)
            .open(part)?;
        let meta = folder.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & REPARSE_POINT != 0 {
            return Err(invalid());
        }
        held.push(folder);
    }
    Ok(held)
}

/// A write must validate even its last component before creating a folder.
pub(crate) fn parents(path: &Path, create: bool) -> io::Result<Vec<File>> {
    validate(path)?;
    folders(path.parent().ok_or_else(invalid)?, create)
}

pub(crate) fn check_destination(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => regular(&meta),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn open(path: &Path, options: &mut OpenOptions, share: u32) -> io::Result<File> {
    let file = options
        .share_mode(share)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    regular(&file.metadata()?)?;
    Ok(file)
}

/// The handle and its parent chain live for the same full lock interval.
#[derive(Debug)]
pub(crate) struct Exclusive {
    pub(crate) file: File,
    _folders: Vec<File>,
}

pub(crate) fn exclusive(path: &Path, create_dirs: bool) -> io::Result<Exclusive> {
    let dirs = parents(path, create_dirs)?;
    let file = open(
        path,
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
        0,
    )?;
    Ok(Exclusive {
        file,
        _folders: dirs,
    })
}

pub(crate) fn append(path: &Path) -> io::Result<File> {
    let _dirs = parents(path, false)?;
    open(
        path,
        OpenOptions::new().create(true).append(true),
        READ_WRITE,
    )
}

pub(crate) fn reader(path: &Path) -> io::Result<File> {
    let _dirs = parents(path, false)?;
    open(path, OpenOptions::new().read(true), READ_WRITE | DELETE)
}

pub(crate) fn text(path: &Path) -> io::Result<String> {
    let mut text = String::new();
    reader(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// Only called with the parent chain held. Never truncate a pre-existing file.
pub(crate) fn temporary(path: &Path) -> io::Result<File> {
    validate(path)?;
    open(path, OpenOptions::new().write(true).create_new(true), 0)
}
