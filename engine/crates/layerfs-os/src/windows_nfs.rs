//! Windows Client for NFS names, pinned opens and synchronous file write-out.
//! The caller verifies the live UNC attachment and owns its client.
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io,
    net::Ipv4Addr,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
};

// The Windows NFS client and LayerFS both admit at most 255 ASCII name bytes.
pub(crate) const MAXIMUM_NAME_BYTES: usize = 255;
const READ_ATTRIBUTES: u32 = 0x80;
const SHARE_READ_WRITE: u32 = 3;
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const BACKUP_SEMANTICS: u32 = 0x0200_0000;
const REPARSE_POINT: u32 = 0x400;
pub(crate) fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected a Windows NFS leaf name",
    )
}

/// The native client may translate non-ASCII names through its own code
/// page. Do not guess an encoding, allow a device, or permit a suffix that
/// the redirector could discard. A client bookkeeping name can mean unlink.
pub(crate) fn component(value: &str) -> io::Result<()> {
    if !value.is_ascii() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NFS client encoding is unknown",
        ));
    }
    if value.is_empty()
        || value.len() > MAXIMUM_NAME_BYTES
        || value.ends_with([' ', '.'])
        || value
            .bytes()
            .any(|b| b.is_ascii_control() || b"\\/:*?\"<>|".contains(&b))
    {
        return Err(invalid());
    }
    let upper = value.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or_default().trim_end();
    if matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || matches!(
            stem.as_bytes(),
            [b'C', b'O', b'M', b'0'..=b'9'] | [b'L', b'P', b'T', b'0'..=b'9']
        )
        || upper.strip_prefix(".NFS").is_some_and(|n| {
            let hex = |s: &str| s.bytes().all(|c| c.is_ascii_hexdigit());
            (n.len() == 24 && hex(n))
                || n.strip_prefix('.')
                    .and_then(|s| s.split_once('.'))
                    .is_some_and(|(a, b)| a.len() == 8 && b.len() == 4 && hex(a) && hex(b))
        })
    {
        return Err(invalid());
    }
    Ok(())
}

/// Hold each parent without delete sharing until the leaf operation ends.
/// A caller cannot request an open outside this private loopback export.
pub(crate) fn open(
    host: Ipv4Addr,
    share: &str,
    relative: &str,
    leaf: &mut OpenOptions,
) -> io::Result<(File, Vec<File>)> {
    for part in relative.split('/') {
        component(part)?;
    }
    pinned(host, share, relative.split('/'), leaf)
}

fn pinned<'a>(
    host: Ipv4Addr,
    share: &'a str,
    relative: impl Iterator<Item = &'a str>,
    leaf: &mut OpenOptions,
) -> io::Result<(File, Vec<File>)> {
    // The controller supplies the exact private MNT path without its
    // initial slash. Only the fixed directory and one checked nonce
    // may precede the relative path. Hold the child like every parent.
    let child = share.strip_prefix("layerfs/");
    let nonce = child.unwrap_or(share);
    if !matches!(host.octets(), [127, 0, 1..=254, 1..=254])
        || nonce.len() != 32
        || !nonce
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(invalid());
    }
    let share = if child.is_some() { "layerfs" } else { share };
    let mut path = PathBuf::from(format!(r"\\{}\{}", host, share));
    let mut parents = Vec::new();
    let mut parts = child.into_iter().chain(relative).peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let last = parts.peek().is_none();
        let mut dir = OpenOptions::new();
        dir.access_mode(READ_ATTRIBUTES)
            .share_mode(SHARE_READ_WRITE);
        let file = if last { &mut *leaf } else { &mut dir }
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(&path)?;
        let meta = file.metadata()?;
        if meta.file_attributes() & REPARSE_POINT != 0 || (!last && !meta.is_dir()) {
            return Err(invalid());
        }
        if last {
            return Ok((file, parents));
        }
        parents.push(file);
    }
    Err(invalid())
}

/// Open the private directory itself for an observation of the Windows
/// client's grant. No child enumeration or writes. A bare public share
/// or a direct/drive path cannot be used as the private UNC directory.
pub fn private_root(host: Ipv4Addr, share: &str) -> io::Result<File> {
    if !share.starts_with("layerfs/") {
        return Err(invalid());
    }
    let mut options = OpenOptions::new();
    options
        .access_mode(READ_ATTRIBUTES)
        .share_mode(SHARE_READ_WRITE);
    let (file, _) = pinned(host, share, std::iter::empty(), &mut options)?;
    if !file.metadata()?.is_dir() {
        return Err(invalid());
    }
    Ok(file)
}

/// A checked, borrowed list. Custody can only change after validating the
/// entire manifest. No paths are exposed by a Debug implementation.
pub struct Writers<'a>(&'a [String]);

/// Validate every name before performing any I/O. A writer has a single
/// spelling in the list even on a case-insensitive client.
pub fn validate_writers(files: &[String]) -> io::Result<Writers<'_>> {
    if files.is_empty() {
        return Err(invalid());
    }
    let mut seen = BTreeSet::new();
    for name in files {
        for part in name.split('/') {
            component(part)?;
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(invalid());
        }
    }
    Ok(Writers(files))
}

/// Require existing regular files on the current Windows NFS export.
/// Open without write/delete sharing, excluding other writable handles.
/// Keep those opens and pinned directories until all flushes finish. The
/// controller must keep writers paused through the Commit answer.
/// A successful flush covers only these files. Mappings and unaccounted
/// writers are outside this contract. The overlay itself is never synced.
pub fn flush_writers(host: Ipv4Addr, share: &str, Writers(files): Writers<'_>) -> io::Result<()> {
    let mut held = Vec::new();
    for name in files {
        let mut options = OpenOptions::new();
        options.write(true).share_mode(1); // FILE_SHARE_READ
        let (file, parents) = pinned(host, share, name.split('/'), &mut options)?;
        if !file.metadata()?.is_file() {
            return Err(invalid());
        }
        held.push((file, parents));
    }
    for (file, _) in &held {
        file.sync_all()?;
    }
    Ok(())
}
