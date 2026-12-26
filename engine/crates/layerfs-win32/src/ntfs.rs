//! Native file identity and physical size for the Windows spike's private backing files.
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::*;

/// Refuse UNC, removable media, reparse points and non-NTFS volumes.
pub fn local(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    let denied =
        || io::Error::other("expected a local fixed NTFS directory without reparse points");
    let path = std::path::absolute(path)?;
    let drive = match path.components().next() {
        Some(std::path::Component::Prefix(p)) => match p.kind() {
            std::path::Prefix::Disk(d) | std::path::Prefix::VerbatimDisk(d) => d,
            _ => return Err(denied()),
        },
        _ => return Err(denied()),
    };
    for dir in path.ancestors() {
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(denied());
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let root = [drive as u16, 58, 92, 0];
    let mut kind = [0u16; 32];
    let null = std::ptr::null_mut();
    // SAFETY: buffers are valid for the supplied lengths and the handle stays live.
    unsafe {
        if GetDriveTypeW(root.as_ptr()) != 3
            || GetVolumeInformationByHandleW(
                file.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                null,
                null,
                null,
                kind.as_mut_ptr(),
                kind.len() as u32,
            ) == 0
        {
            return Err(denied());
        }
    }
    if kind[..5] != [78, 84, 70, 83, 0] {
        return Err(denied());
    }
    Ok(())
}

/// File identity and NTFS change timestamp for checking a project import.
pub fn source_info(file: &File) -> io::Result<(u64, u64, i64)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: live borrowed handle and correctly sized SDK output buffers.
    unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0
            || GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    // Only a true symlink opened without traversal may reach read_link.
    // Junctions and every other reparse tag remain unsupported.
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: live handle opened without traversal and a sized SDK output.
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileAttributeTagInfo,
                (&mut tag as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
                size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        const SYMLINK_TAG: u32 = 0xa000000c;
        if tag.ReparseTag != SYMLINK_TAG || !file.metadata()?.file_type().is_symlink() {
            return Err(io::Error::other("unsupported source reparse point"));
        }
    }
    Ok((
        info.dwVolumeSerialNumber.into(),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        basic.ChangeTime,
    ))
}

/// Stable identity of a single-link local file, with current allocation.
#[derive(Debug)]
pub struct Observation {
    /// Volume serial and NTFS file reference.
    pub identity: (u64, u64),
    /// Number of bytes allocated on disk.
    pub allocated: u64,
    /// End of file.
    pub length: u64,
}

fn observe(file: &File) -> io::Result<Observation> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut size = FILE_STANDARD_INFO::default();
    // SAFETY: the borrowed handle stays open and both output buffers have the SDK layout.
    unsafe {
        if GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0
            || GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileStandardInfo,
                (&mut size as *mut FILE_STANDARD_INFO).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0
        || info.nNumberOfLinks != 1
        || size.DeletePending
        || size.AllocationSize < 0
        || size.EndOfFile < 0
    {
        return Err(io::Error::other("invalid overlay file"));
    }
    Ok(Observation {
        identity: (
            info.dwVolumeSerialNumber.into(),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        ),
        allocated: size.AllocationSize as u64,
        length: size.EndOfFile as u64,
    })
}

/// Reject reparse points, extra links and replacement of a retained file.
pub fn checked_file(file: &File, path: &Path) -> io::Result<Observation> {
    let held = observe(file)?;
    let named = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if observe(&named)?.identity != held.identity {
        return Err(io::Error::other("overlay path changed"));
    }
    Ok(held)
}

/// Publish a retained checkpoint within its verified private directory.
/// Never copy across volumes or replace the first occupant of a new slot.
pub fn install_checkpoint(tmp: &Path, destination: &Path, replace: bool) -> io::Result<()> {
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut text = path.as_os_str().encode_wide().collect::<Vec<_>>();
        if text.contains(&0) {
            return Err(io::Error::other("invalid checkpoint path"));
        }
        text.push(0);
        Ok(text)
    }
    let denied = || io::Error::other("expected separate checkpoint files in one directory");
    let dir = tmp.parent().ok_or_else(denied)?;
    if destination.parent() != Some(dir) || tmp == destination {
        return Err(denied());
    }
    local(dir)?;
    // Use one absolute, verbatim parent for both names, including long paths.
    let root = dir.canonicalize()?;
    let from = wide(&root.join(tmp.file_name().ok_or_else(denied)?))?;
    let to = wide(&root.join(destination.file_name().ok_or_else(denied)?))?;
    let mut flags = MOVEFILE_WRITE_THROUGH;
    if replace {
        flags |= MOVEFILE_REPLACE_EXISTING;
    }
    // SAFETY: both owned, NUL-terminated UTF-16 buffers remain live for
    // this synchronous call. No deferred move or cross-volume copy.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Bytes available to this caller on the directory's volume.
pub fn available(directory: &Path) -> io::Result<u64> {
    let directory: Vec<_> = directory.as_os_str().encode_wide().chain([0]).collect();
    let mut bytes = 0;
    // SAFETY: a live NUL-terminated directory, one u64 output and two optional null outputs.
    if unsafe {
        GetDiskFreeSpaceExW(
            directory.as_ptr(),
            &mut bytes,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes)
}
