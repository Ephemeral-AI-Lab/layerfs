//! Safe macOS types and kernel attribute-buffer parsers shared by `darwin.rs`.
use super::Stat;
use nix::libc;
use std::{ffi::CString, io, os::unix::ffi::OsStrExt, path::Path};

pub(super) const ATTR_CMN_NAME: u32 = 0x0000_0001;
pub(super) const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
pub(super) const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
pub(super) const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
pub(super) const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
pub(super) const ATTR_CMN_FILEID: u32 = 0x0200_0000;
pub(super) const ATTR_CMN_PARENTID: u32 = 0x0400_0000;
pub(super) const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
pub(super) const ATTR_VOL_INFO: u32 = 0x8000_0000;
pub(super) const ATTR_VOL_FILECOUNT: u32 = 0x0000_0400;
pub(super) const ATTR_VOL_DIRCOUNT: u32 = 0x0000_0800;
pub(super) const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
const VREG: u32 = 1;
const VDIR: u32 = 2;
const VLNK: u32 = 5;

/// Entry kind reported by `getattrlistbulk(2)` and `searchfs(2)`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BulkEntryKind {
    /// Regular file (`VREG`).
    File,
    /// Directory (`VDIR`).
    Dir,
    /// Symbolic link (`VLNK`).
    Symlink,
    /// Any other filesystem object type.
    Other,
}

/// One directory entry returned by [`super::read_dir_bulk`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BulkEntry {
    /// Raw entry filename bytes (never `.` or `..`).
    pub name: Vec<u8>,
    /// Object kind (`VREG`, `VDIR`, `VLNK`, or `Other`).
    pub kind: BulkEntryKind,
    /// Full POSIX mode bits (`st_mode & 0o7777`).
    pub mode: u32,
    /// Logical file size in bytes (0 for directories).
    pub size: u64,
    /// Modification time seconds.
    pub mtime_sec: i64,
    /// Modification time nanoseconds.
    pub mtime_nsec: u32,
    /// Status-change time seconds.
    pub ctime_sec: i64,
    /// Status-change time nanoseconds.
    pub ctime_nsec: u32,
    /// Volume-local inode number (`ATTR_CMN_FILEID`).
    pub ino: u64,
}

/// Nanosecond volume modification stamp from `getattrlist(2)` (`ATTR_VOL_INFO`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VolModStamp {
    /// Volume modification time seconds.
    pub mod_sec: i64,
    /// Volume modification time nanoseconds.
    pub mod_nsec: i64,
    /// Total file count on the volume.
    pub file_count: u32,
    /// Total directory count on the volume.
    pub dir_count: u32,
}

/// One catalog hit returned by [`super::search_changed_since`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchHit {
    /// Entry filename bytes.
    pub name: Vec<u8>,
    /// Entry kind (`VREG`, `VDIR`, `VLNK`, or `Other`).
    pub kind: BulkEntryKind,
    /// Volume-local inode number.
    pub ino: u64,
    /// Parent directory inode number.
    pub parent_ino: u64,
}

/// Result of [`super::search_changed_since`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SearchOutcome {
    /// Complete set of catalog hits within the requested limit.
    Hits(Vec<SearchHit>),
    /// More than `max_matches` entries matched; fall back to full scan.
    Overflow,
}

pub(super) fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

pub(super) fn cpath(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))
}

pub(super) fn c_char_lossy(buf: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `ps`'s state letters for `p_stat`, and the start time in microseconds:
/// equal for the same process, different for another under the same id.
pub(super) fn from_info(info: &libc::proc_bsdinfo) -> Stat {
    let state = match info.pbi_status {
        1 => b'I',
        2 => b'R',
        3 => b'S',
        4 => b'T',
        libc::SZOMB => b'Z',
        _ => b'?',
    };
    Stat {
        state,
        group: info.pbi_pgid,
        start: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
    }
}

pub(super) fn uuid(text: &str) -> Option<u128> {
    let text = text.trim_end_matches('\0').trim();
    let hex: String = text.chars().filter(|c| *c != '-').collect();
    (hex.len() == 32)
        .then(|| u128::from_str_radix(&hex, 16).ok())
        .flatten()
}

/// Sets both atime and mtime of `path` without following symlinks (`utimensat`).
pub fn set_mtime_nofollow(path: &Path, seconds: i64, nanoseconds: u32) -> io::Result<()> {
    let ts = nix::sys::time::TimeSpec::new(seconds, i64::from(nanoseconds));
    nix::sys::stat::utimensat(
        nix::fcntl::AT_FDCWD,
        path,
        &ts,
        &ts,
        nix::sys::stat::UtimensatFlags::NoFollowSymlink,
    )
    .map_err(io::Error::from)
}

/// Sets both atime and mtime of an already-open file descriptor (`futimens`).
pub fn set_mtime_fd(file: &std::fs::File, seconds: i64, nanoseconds: u32) -> io::Result<()> {
    let ts = nix::sys::time::TimeSpec::new(seconds, i64::from(nanoseconds));
    nix::sys::stat::futimens(file, &ts, &ts).map_err(io::Error::from)
}

fn obj_kind(raw: u32) -> BulkEntryKind {
    match raw {
        VREG => BulkEntryKind::File,
        VDIR => BulkEntryKind::Dir,
        VLNK => BulkEntryKind::Symlink,
        _ => BulkEntryKind::Other,
    }
}

fn read_u32_ne(buf: &[u8], off: usize) -> io::Result<u32> {
    let s = buf.get(off..off + 4).ok_or_else(|| invalid("attr u32"))?;
    Ok(u32::from_ne_bytes(s.try_into().unwrap()))
}

fn read_i32_ne(buf: &[u8], off: usize) -> io::Result<i32> {
    let s = buf.get(off..off + 4).ok_or_else(|| invalid("attr i32"))?;
    Ok(i32::from_ne_bytes(s.try_into().unwrap()))
}

fn read_u64_ne(buf: &[u8], off: usize) -> io::Result<u64> {
    let s = buf.get(off..off + 8).ok_or_else(|| invalid("attr u64"))?;
    Ok(u64::from_ne_bytes(s.try_into().unwrap()))
}

fn read_i64_ne(buf: &[u8], off: usize) -> io::Result<i64> {
    let s = buf.get(off..off + 8).ok_or_else(|| invalid("attr i64"))?;
    Ok(i64::from_ne_bytes(s.try_into().unwrap()))
}

fn read_attr_name(rec: &[u8], off: usize) -> io::Result<Vec<u8>> {
    let data_off = read_i32_ne(rec, off)?;
    let data_len = read_u32_ne(rec, off + 4)? as usize;
    let start = off
        .checked_add_signed(data_off as isize)
        .ok_or_else(|| invalid("attr name offset"))?;
    let raw = rec
        .get(start..start.saturating_add(data_len))
        .ok_or_else(|| invalid("attr name bounds"))?;
    Ok(match raw.iter().position(|&b| b == 0) {
        Some(nul) => raw[..nul].to_vec(),
        None => raw.to_vec(),
    })
}

pub(super) fn parse_bulk_records(
    buf: &[u8],
    count: usize,
    entries: &mut Vec<BulkEntry>,
) -> io::Result<()> {
    let mut offset = 0usize;
    for _ in 0..count {
        let rec_len = read_u32_ne(buf, offset)? as usize;
        if rec_len < 24 || offset.saturating_add(rec_len) > buf.len() {
            return Err(invalid("getattrlistbulk record length"));
        }
        let rec = &buf[offset..offset + rec_len];
        offset += rec_len;
        let (ret_common, ret_file) = (read_u32_ne(rec, 4)?, read_u32_ne(rec, 16)?);
        let mut cur = 24usize;
        let name = if ret_common & ATTR_CMN_NAME != 0 {
            let n = read_attr_name(rec, cur)?;
            cur += 8;
            n
        } else {
            return Err(invalid("getattrlistbulk missing name"));
        };
        let kind = if ret_common & ATTR_CMN_OBJTYPE != 0 {
            let k = obj_kind(read_u32_ne(rec, cur)?);
            cur += 4;
            k
        } else {
            return Err(invalid("getattrlistbulk missing objtype"));
        };
        let (mtime_sec, mtime_nsec) = if ret_common & ATTR_CMN_MODTIME != 0 {
            let p = (
                read_i64_ne(rec, cur)?,
                u32::try_from(read_i64_ne(rec, cur + 8)?).unwrap_or(0),
            );
            cur += 16;
            p
        } else {
            (0, 0)
        };
        let (ctime_sec, ctime_nsec) = if ret_common & ATTR_CMN_CHGTIME != 0 {
            let p = (
                read_i64_ne(rec, cur)?,
                u32::try_from(read_i64_ne(rec, cur + 8)?).unwrap_or(0),
            );
            cur += 16;
            p
        } else {
            (0, 0)
        };
        let mode = if ret_common & ATTR_CMN_ACCESSMASK != 0 {
            let m = read_u32_ne(rec, cur)? & 0o7777;
            cur += 4;
            m
        } else {
            0
        };
        let ino = if ret_common & ATTR_CMN_FILEID != 0 {
            let id = read_u64_ne(rec, cur)?;
            cur += 8;
            id
        } else {
            0
        };
        let size = if ret_file & ATTR_FILE_DATALENGTH != 0 {
            u64::try_from(read_i64_ne(rec, cur)?).unwrap_or(0)
        } else {
            0
        };
        if name == b"." || name == b".." {
            continue;
        }
        entries.push(BulkEntry {
            name,
            kind,
            mode,
            size,
            mtime_sec,
            mtime_nsec,
            ctime_sec,
            ctime_nsec,
            ino,
        });
    }
    Ok(())
}

pub(super) fn parse_vol_stamp(buf: &[u8]) -> io::Result<VolModStamp> {
    if (read_u32_ne(buf, 0)? as usize) < 28 {
        return Err(invalid("getattrlist volume stamp truncated"));
    }
    Ok(VolModStamp {
        mod_sec: read_i64_ne(buf, 4)?,
        mod_nsec: read_i64_ne(buf, 12)?,
        file_count: read_u32_ne(buf, 20)?,
        dir_count: read_u32_ne(buf, 24)?,
    })
}

pub(super) fn parse_search_records(
    buf: &[u8],
    count: usize,
    max_matches: usize,
    hits: &mut Vec<SearchHit>,
) -> io::Result<bool> {
    let mut pos = 0usize;
    for _ in 0..count {
        let rec_len = read_u32_ne(buf, pos)? as usize;
        if rec_len < 32 || pos + rec_len > buf.len() {
            return Err(invalid("searchfs record length"));
        }
        let rec = &buf[pos..pos + rec_len];
        pos += rec_len;
        hits.push(SearchHit {
            name: read_attr_name(rec, 4)?,
            kind: obj_kind(read_u32_ne(rec, 12)?),
            ino: read_u64_ne(rec, 16)?,
            parent_ino: read_u64_ne(rec, 24)?,
        });
        if hits.len() > max_matches {
            return Ok(true);
        }
    }
    Ok(false)
}
