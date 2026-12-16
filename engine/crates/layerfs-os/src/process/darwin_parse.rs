//! Safe macOS types and kernel attribute-buffer parsers shared by `darwin.rs`.
use super::Stat;
use nix::libc;
use std::{ffi::CString, fmt::Write as _, io, os::unix::ffi::OsStrExt, path::Path};

pub(super) const ATTR_CMN_NAME: u32 = 0x0000_0001;
pub(super) const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
pub(super) const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
pub(super) const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
pub(super) const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
pub(super) const ATTR_CMN_FILEID: u32 = 0x0200_0000;
pub(super) const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
pub(super) const ATTR_VOL_INFO: u32 = 0x8000_0000;
pub(super) const ATTR_VOL_FILECOUNT: u32 = 0x0000_0400;
pub(super) const ATTR_VOL_DIRCOUNT: u32 = 0x0000_0800;
pub(super) const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct AttrList {
    pub bitmapcount: u16,
    pub reserved: u16,
    pub commonattr: u32,
    pub volattr: u32,
    pub dirattr: u32,
    pub fileattr: u32,
    pub forkattr: u32,
}

impl AttrList {
    pub(super) const fn new(commonattr: u32, volattr: u32, fileattr: u32) -> Self {
        Self {
            bitmapcount: 5,
            reserved: 0,
            commonattr,
            volattr,
            dirattr: 0,
            fileattr,
            forkattr: 0,
        }
    }
}

#[repr(C)]
pub(super) struct ApfsMountArgs {
    pub fspec: *const libc::c_char,
    pub apfs_flags: u64,
    pub mount_mode: u16,
    pub pad1: u16,
    pub unk_flags: u32,
    pub middle: [u8; 0x12c],
    pub uid: u32,
    pub gid: u32,
    pub tail_pad: [u32; 4],
}

impl ApfsMountArgs {
    pub(super) fn new(fspec: *const libc::c_char, flags: libc::c_int, mount_mode: u16) -> Self {
        Self {
            fspec,
            apfs_flags: u64::from(flags as u32),
            mount_mode,
            pad1: 0,
            unk_flags: 0,
            middle: [0; 0x12c],
            uid: 99,
            gid: 99,
            tail_pad: [0; 4],
        }
    }
}

pub(super) fn parse_boottime(raw: &[u8]) -> io::Result<u128> {
    let bad = || invalid("kern.boottime");
    if raw.len() != std::mem::size_of::<libc::timeval>() {
        return Err(bad());
    }
    let (sec, rest) = raw.split_at(std::mem::size_of::<libc::time_t>());
    let usec = &rest[..std::mem::size_of::<libc::suseconds_t>()];
    let sec = libc::time_t::from_ne_bytes(sec.try_into().map_err(|_| bad())?);
    let usec = libc::suseconds_t::from_ne_bytes(usec.try_into().map_err(|_| bad())?);
    Ok(u128::try_from(sec).map_err(|_| bad())? * 1_000_000
        + u128::try_from(usec).map_err(|_| bad())?)
}

/// Entry kind reported by `getattrlistbulk(2)`.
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

/// One borrowed directory entry yielded by [`super::visit_dir_bulk_fd`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BulkEntryRef<'a> {
    /// Raw entry filename bytes borrowed from the `getattrlistbulk(2)` buffer.
    pub name: &'a [u8],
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
    let hex: String = text
        .trim_end_matches('\0')
        .trim()
        .chars()
        .filter(|c| *c != '-')
        .collect();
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

struct AttrCursor<'a>(&'a [u8], usize);

impl<'a> AttrCursor<'a> {
    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let s = self
            .0
            .get(self.1..self.1 + N)
            .ok_or_else(|| invalid("attr field"))?;
        self.1 += N;
        Ok(s.try_into().unwrap())
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_ne_bytes(self.take()?))
    }
    fn i32(&mut self) -> io::Result<i32> {
        Ok(i32::from_ne_bytes(self.take()?))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_ne_bytes(self.take()?))
    }
    fn i64(&mut self) -> io::Result<i64> {
        Ok(i64::from_ne_bytes(self.take()?))
    }
    fn timespec(&mut self) -> io::Result<(i64, u32)> {
        Ok((self.i64()?, u32::try_from(self.i64()?).unwrap_or(0)))
    }
    fn name_ref(&mut self) -> io::Result<&'a [u8]> {
        let base = self.1;
        let (off, len) = (self.i32()? as isize, self.u32()? as usize);
        let start = base
            .checked_add_signed(off)
            .ok_or_else(|| invalid("attr name offset"))?;
        let raw = self
            .0
            .get(start..start.saturating_add(len))
            .ok_or_else(|| invalid("attr name bounds"))?;
        Ok(raw.split(|&b| b == 0).next().unwrap_or(raw))
    }
}

pub(super) fn visit_bulk_records<E>(
    buf: &[u8],
    count: usize,
    mut on_entry: impl FnMut(BulkEntryRef<'_>) -> Result<(), E>,
) -> Result<Result<(), E>, io::Error> {
    let mut offset = 0usize;
    for _ in 0..count {
        let mut head = AttrCursor(buf, offset);
        let rec_len = head.u32()? as usize;
        if rec_len < 24 || offset.saturating_add(rec_len) > buf.len() {
            return Err(invalid("getattrlistbulk record length"));
        }
        let rec = &buf[offset..offset + rec_len];
        offset += rec_len;
        let ret_common = AttrCursor(rec, 4).u32()?;
        let ret_file = AttrCursor(rec, 16).u32()?;
        let mut c = AttrCursor(rec, 24);
        if ret_common & ATTR_CMN_NAME == 0 {
            return Err(invalid("getattrlistbulk missing name"));
        }
        let name = c.name_ref()?;
        if ret_common & ATTR_CMN_OBJTYPE == 0 {
            return Err(invalid("getattrlistbulk missing objtype"));
        }
        let kind = match c.u32()? {
            1 => BulkEntryKind::File,
            2 => BulkEntryKind::Dir,
            5 => BulkEntryKind::Symlink,
            _ => BulkEntryKind::Other,
        };
        let (mtime_sec, mtime_nsec) = if ret_common & ATTR_CMN_MODTIME != 0 {
            c.timespec()?
        } else {
            (0, 0)
        };
        let (ctime_sec, ctime_nsec) = if ret_common & ATTR_CMN_CHGTIME != 0 {
            c.timespec()?
        } else {
            (0, 0)
        };
        let mode = if ret_common & ATTR_CMN_ACCESSMASK != 0 {
            c.u32()? & 0o7777
        } else {
            0
        };
        let ino = if ret_common & ATTR_CMN_FILEID != 0 {
            c.u64()?
        } else {
            0
        };
        let size = if ret_file & ATTR_FILE_DATALENGTH != 0 {
            u64::try_from(c.i64()?).unwrap_or(0)
        } else {
            0
        };
        if name == b"." || name == b".." {
            continue;
        }
        if let Err(err) = on_entry(BulkEntryRef {
            name,
            kind,
            mode,
            size,
            mtime_sec,
            mtime_nsec,
            ctime_sec,
            ctime_nsec,
            ino,
        }) {
            return Ok(Err(err));
        }
    }
    Ok(Ok(()))
}

pub(super) fn parse_vol_stamp(buf: &[u8]) -> io::Result<VolModStamp> {
    let mut c = AttrCursor(buf, 0);
    if (c.u32()? as usize) < 28 {
        return Err(invalid("getattrlist volume stamp truncated"));
    }
    Ok(VolModStamp {
        mod_sec: c.i64()?,
        mod_nsec: c.i64()?,
        file_count: c.u32()?,
        dir_count: c.u32()?,
    })
}

/// Reads every entry of `dir` along with its `stat` attributes in batched
/// `getattrlistbulk(2)` calls, avoiding per-entry `lstat(2)` syscalls.
pub fn read_dir_bulk(dir: &Path) -> io::Result<Vec<BulkEntry>> {
    let (mut buf, mut entries) = (vec![0u8; 64 * 1024], Vec::new());
    read_dir_bulk_into(dir, &mut buf, &mut entries)?;
    Ok(entries)
}

/// Reads every entry of an already-open directory descriptor via `getattrlistbulk(2)`.
pub fn read_dir_bulk_fd(
    fd: std::os::fd::RawFd,
    buf: &mut Vec<u8>,
    entries: &mut Vec<BulkEntry>,
) -> io::Result<()> {
    entries.clear();
    let _ = super::darwin::visit_dir_bulk_fd::<std::convert::Infallible>(fd, buf, |e| {
        entries.push(BulkEntry {
            name: e.name.to_vec(),
            kind: e.kind,
            mode: e.mode,
            size: e.size,
            mtime_sec: e.mtime_sec,
            mtime_nsec: e.mtime_nsec,
            ctime_sec: e.ctime_sec,
            ctime_nsec: e.ctime_nsec,
            ino: e.ino,
        });
        Ok(())
    })?;
    Ok(())
}

/// Like [`read_dir_bulk`], reusing caller-owned scratch buffer `buf` and
/// output vector `entries` across directories.
pub fn read_dir_bulk_into(
    dir: &Path,
    buf: &mut Vec<u8>,
    entries: &mut Vec<BulkEntry>,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    read_dir_bulk_fd(super::darwin::open_dir_fd(dir)?.as_raw_fd(), buf, entries)
}

/// This boot's identity as a number, read once per process:
/// `kern.bootsessionuuid`, else `kern.boottime` (seconds and microseconds).
pub fn boot() -> io::Result<u128> {
    static BOOT: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
    if let Some(&b) = BOOT.get() {
        return Ok(b);
    }
    let mut text = [0u8; 64];
    let parsed = super::darwin::sysctl("kern.bootsessionuuid", &mut text)
        .ok()
        .and_then(|n| std::str::from_utf8(&text[..n]).ok().and_then(uuid));
    let boot = match parsed {
        Some(b) => b,
        None => {
            let mut raw = [0u8; std::mem::size_of::<libc::timeval>()];
            let n = super::darwin::sysctl("kern.boottime", &mut raw)?;
            parse_boottime(&raw[..n])?
        }
    };
    Ok(*BOOT.get_or_init(|| boot))
}

type TermHook = (u64, Box<dyn FnOnce() + Send + 'static>);
static TERM_NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static TERM_HOOKS: std::sync::OnceLock<std::sync::Mutex<Vec<TermHook>>> =
    std::sync::OnceLock::new();

pub(super) fn run_term_hooks() {
    if let Some(hooks) = TERM_HOOKS.get() {
        let list = std::mem::take(&mut *hooks.lock().unwrap_or_else(|e| e.into_inner()));
        for (_, cb) in list {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cb));
        }
    }
}

/// Registers a process-termination cleanup hook (run on `SIGTERM` before
/// re-raising `SIGTERM` with `SIG_DFL`) and returns its handle id.
pub fn register_term_cleanup(cb: Box<dyn FnOnce() + Send + 'static>) -> u64 {
    let id = TERM_NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    TERM_HOOKS
        .get_or_init(|| std::sync::Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id, cb));
    super::darwin::ensure_term_handler();
    id
}

/// Removes a previously registered `SIGTERM` cleanup hook on normal drop.
pub fn unregister_term_cleanup(id: u64) {
    if let Some(hooks) = TERM_HOOKS.get() {
        hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(k, _)| *k != id);
    }
}

pub(super) fn raw_disk_path(dev_node: &str) -> io::Result<String> {
    if let Some(rest) = dev_node.strip_prefix("/dev/disk") {
        Ok(format!("/dev/rdisk{rest}"))
    } else if dev_node.starts_with("/dev/rdisk") {
        Ok(dev_node.to_owned())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unexpected disk device path: {dev_node}"),
        ))
    }
}

/// One mounted filesystem entry from macOS `getfsstat(2)` (`MNT_NOWAIT`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MountEntry {
    /// Kernel filesystem identifier (`f_fsid.val`).
    pub fsid: [i32; 2],
    /// Filesystem type name (`f_fstypename`, e.g. `"apfs"`, `"nfs"`).
    pub fstype: String,
    /// Mount point path (`f_mntonname`).
    pub on: String,
    /// Mount source (`f_mntfromname`, e.g. `/dev/disk5s1` or `127.0.0.1:/`).
    pub from: String,
}

/// What the kernel mount table says of a filesystem expected at a mount point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MountPresence {
    /// The topmost mount at the path matches the expected identity.
    Mounted,
    /// A matching mount is still present at the path, covered by a newer mount.
    Covered,
    /// No matching mount is present at the path.
    Gone,
}

/// Classifies `mount_point` in `entries` (ordered oldest-to-newest as returned
/// by `getfsstat(2)`).
pub fn mount_presence(
    entries: &[MountEntry],
    mount_point: &Path,
    is_it: impl Fn(&MountEntry) -> bool,
) -> MountPresence {
    let raw = mount_point.to_string_lossy();
    let alt = mount_point.parent().and_then(|parent| {
        let joined = parent.canonicalize().ok()?.join(mount_point.file_name()?);
        let text = joined.to_string_lossy().into_owned();
        (text != raw).then_some(text)
    });
    let at_path = |e: &MountEntry| e.on == raw || alt.as_deref().is_some_and(|a| e.on == a);
    if entries
        .iter()
        .rev()
        .find(|e| at_path(e))
        .is_some_and(&is_it)
    {
        MountPresence::Mounted
    } else if entries.iter().any(|e| at_path(e) && is_it(e)) {
        MountPresence::Covered
    } else {
        MountPresence::Gone
    }
}

pub(super) fn mount_entry(st: &libc::statfs, fsid: [i32; 2]) -> MountEntry {
    MountEntry {
        fsid,
        fstype: c_char_lossy(&st.f_fstypename),
        on: c_char_lossy(&st.f_mntonname),
        from: c_char_lossy(&st.f_mntfromname),
    }
}

/// Non-blocking kernel mount table listing (`getfsstat(..., MNT_NOWAIT)`) in
/// `/sbin/mount` line format (`<from> on <on> (<fs>)\n`), spawning no process.
pub fn mount_table_fast() -> io::Result<String> {
    let entries = super::darwin::mount_entries()?;
    let mut out = String::with_capacity(entries.len() * 96);
    for e in &entries {
        let _ = writeln!(out, "{} on {} ({})", e.from, e.on, e.fstype);
    }
    Ok(out)
}

/// Unmounts `path` via `unmount(2)` only after verifying its identity in the
/// kernel mount table (`getfsstat(MNT_NOWAIT)`).
pub fn unmount_checked(
    path: &Path,
    force: bool,
    is_it: impl Fn(&MountEntry) -> bool,
) -> io::Result<()> {
    match super::darwin::mount_entries() {
        Ok(entries) => match mount_presence(&entries, path, is_it) {
            MountPresence::Gone => Ok(()),
            MountPresence::Covered => Err(io::Error::from_raw_os_error(libc::EBUSY)),
            MountPresence::Mounted => super::darwin::unmount_path(path, force),
        },
        Err(_) if !force => super::darwin::unmount_path(path, false),
        Err(err) => Err(err),
    }
}
