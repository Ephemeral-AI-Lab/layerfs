//! Source paths in acquisition rows are native Unix bytes or validated UTF-8.
#[cfg(unix)]
pub(crate) use std::fs::{symlink_metadata, Metadata};
use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
};
#[cfg(unix)]
pub(crate) fn from_bytes(name: &[u8]) -> io::Result<&OsStr> {
    use std::os::unix::ffi::OsStrExt;
    Ok(OsStr::from_bytes(name))
}
#[cfg(unix)]
pub(crate) fn file_metadata(file: &std::fs::File) -> io::Result<Metadata> {
    file.metadata()
}

#[cfg(windows)]
pub(crate) use super::windows::{file_metadata, symlink_metadata, Metadata};
#[cfg(windows)]
pub(crate) fn from_bytes(name: &[u8]) -> io::Result<&OsStr> {
    std::str::from_utf8(name)
        .map(OsStr::new)
        .map_err(io::Error::other)
}
pub(crate) fn owned(bytes: Vec<u8>) -> io::Result<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(OsString::from_vec(bytes))
    }
    #[cfg(windows)]
    {
        String::from_utf8(bytes)
            .map(OsString::from)
            .map_err(io::Error::other)
    }
}
pub(crate) fn display(bytes: Vec<u8>) -> std::path::PathBuf {
    owned(bytes)
        .map(Into::into)
        .unwrap_or_else(|_| Path::new("<invalid host path>").to_owned())
}
