//! macOS process facts, which Linux reads from `/proc`: a process's state, group
//! and start time (`proc_pidinfo`, a system call: `ps` is setuid root, which a
//! Seatbelt-sandboxed caller may not execute) and this boot's identity
//! (`sysctlbyname`, the system call behind the `sysctl` tool, so reading it
//! starts no process). Each fact is read once; nothing is retried. The mount table and a forced unmount stay with
//! the Sandbox driver (layerfs-project#112 split them from this file).
use super::Stat;
use nix::libc;
use std::{ffi::CString, io, os::unix::ffi::OsStrExt, path::Path, sync::OnceLock};

/// Wait for volume writeback completion (`SYNC_VOLUME_WAIT = 0x02` in macOS
/// SDK `<unistd.h>`; checked against `<sys/mount.h>`, where `MNT_WAIT = 1` is
/// for `getfsstat(2)`/`vfs_sync` while `sync_volume_np(3)` and its flags live
/// in `<unistd.h>`).
const SYNC_VOLUME_WAIT: libc::c_int = 0x02;

/// The value of kernel variable `name` into `buffer` (`sysctlbyname`), or
/// its failure; answers how many bytes the kernel wrote.
#[allow(unsafe_code)]
fn sysctl(name: &str, buffer: &mut [u8]) -> io::Result<usize> {
    let name = CString::new(name).map_err(|_| invalid("sysctl name"))?;
    let mut size: libc::size_t = buffer.len();
    // SAFETY: `name` is NUL-terminated and alive for the call; the kernel
    // writes at most `size` bytes into `buffer` and stores the count in
    // `size`; no new value is set (null pointer, length 0).
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(size.min(buffer.len()))
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// State, process group and start time of `pid` from the kernel
/// (`proc_pidinfo`, `PROC_PIDTBSDINFO`); `NotFound` when no such process
/// exists. Not `ps`: it is setuid root, and a sandboxed caller (dsh's
/// Seatbelt profile for agents' bash) may not execute it.
#[allow(unsafe_code)]
pub fn stat(pid: u32) -> io::Result<Stat> {
    let id = i32::try_from(pid).map_err(|_| invalid("process id width"))?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer is a proc_bsdinfo of exactly `size` bytes.
    let got = unsafe {
        libc::proc_pidinfo(
            id,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if got <= 0 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::ESRCH) | Some(0) | None => io::Error::from(io::ErrorKind::NotFound),
            _ => error,
        });
    }
    if got != size {
        return Err(invalid("proc_bsdinfo size"));
    }
    // SAFETY: the kernel filled all `size` bytes.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid {
        return Err(invalid("proc_bsdinfo pid"));
    }
    Ok(from_info(&info))
}

/// `ps`'s state letters for `p_stat`, and the start time in microseconds:
/// equal for the same process, different for another under the same id.
fn from_info(info: &libc::proc_bsdinfo) -> Stat {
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

/// Every process now, with its stat (`proc_listallpids`); a process that
/// ends or is not readable between the listing and its read is left out.
#[allow(unsafe_code)]
pub fn processes() -> io::Result<Vec<(u32, Stat)>> {
    // SAFETY: a null buffer asks only for the count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut pids = vec![0 as libc::pid_t; count as usize + 64];
    let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: `pids` holds `bytes` bytes of pid_t.
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if listed < 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate((listed as usize).min(pids.len()));
    Ok(pids
        .into_iter()
        .filter(|pid| *pid > 0)
        .filter_map(|pid| {
            let pid = pid as u32;
            stat(pid).ok().map(|stat| (pid, stat))
        })
        .collect())
}

/// This boot's identity as a number, read once per process:
/// `kern.bootsessionuuid`, else `kern.boottime` (seconds and microseconds).
pub fn boot() -> io::Result<u128> {
    static BOOT: OnceLock<u128> = OnceLock::new();
    if let Some(boot) = BOOT.get() {
        return Ok(*boot);
    }
    let mut text = [0u8; 64];
    let uuid = sysctl("kern.bootsessionuuid", &mut text)
        .ok()
        .and_then(|len| std::str::from_utf8(&text[..len]).ok().and_then(uuid));
    let boot = match uuid {
        Some(boot) => boot,
        None => boottime()?,
    };
    Ok(*BOOT.get_or_init(|| boot))
}

fn uuid(text: &str) -> Option<u128> {
    let text = text.trim_end_matches('\0').trim();
    let hex: String = text.chars().filter(|c| *c != '-').collect();
    (hex.len() == 32)
        .then(|| u128::from_str_radix(&hex, 16).ok())
        .flatten()
}

/// `kern.boottime` (a `timeval`) as seconds * 10^6 + microseconds: the
/// number `sysctl -n kern.boottime`'s `{ sec, usec }` gave before.
fn boottime() -> io::Result<u128> {
    let mut raw = [0u8; std::mem::size_of::<libc::timeval>()];
    let bad = || invalid("kern.boottime");
    if sysctl("kern.boottime", &mut raw)? != raw.len() {
        return Err(bad());
    }
    // `timeval` is `tv_sec` (`time_t`) then `tv_usec` (`suseconds_t`)
    let (sec, rest) = raw.split_at(std::mem::size_of::<libc::time_t>());
    let usec = &rest[..std::mem::size_of::<libc::suseconds_t>()];
    let sec = libc::time_t::from_ne_bytes(sec.try_into().map_err(|_| bad())?);
    let usec = libc::suseconds_t::from_ne_bytes(usec.try_into().map_err(|_| bad())?);
    let sec = u128::try_from(sec).map_err(|_| bad())?;
    Ok(sec * 1_000_000 + u128::try_from(usec).map_err(|_| bad())?)
}

/// Flush buffered writes on the volume containing `path` and wait for
/// completion (`sync_volume_np(path, SYNC_VOLUME_WAIT)`).
#[allow(unsafe_code)]
pub fn sync_volume_wait(path: &Path) -> io::Result<()> {
    extern "C" {
        fn sync_volume_np(path: *const libc::c_char, flags: libc::c_int) -> libc::c_int;
    }
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))?;
    // SAFETY: `c_path` is a valid NUL-terminated C string alive for the call,
    // and `SYNC_VOLUME_WAIT` is the documented wait flag for `sync_volume_np`.
    let rc = unsafe { sync_volume_np(c_path.as_ptr(), SYNC_VOLUME_WAIT) };
    match rc {
        0 => Ok(()),
        1.. => Err(io::Error::from_raw_os_error(rc)),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Copy-on-write clone `src` to `dst` on APFS (`clonefile(src, dst, 0)`).
#[allow(unsafe_code)]
pub fn clonefile(src: &Path, dst: &Path) -> io::Result<()> {
    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
            -> libc::c_int;
    }
    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "src contains interior NUL"))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "dst contains interior NUL"))?;
    // SAFETY: `c_src` and `c_dst` are valid NUL-terminated C strings alive for the call.
    let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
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

/// Unmounts `path` directly via `unmount(2)` (`MNT_FORCE` when `force` is true).
#[allow(unsafe_code)]
pub fn unmount_path(path: &Path, force: bool) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains interior NUL"))?;
    let flags = if force { libc::MNT_FORCE } else { 0 };
    // SAFETY: `c_path` is a valid NUL-terminated C string alive for the call.
    let rc = unsafe { libc::unmount(c_path.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Ejects an unmounted virtual disk image device (`/dev/diskN` or `/dev/rdiskN`)
/// directly via `DKIOCEJECT` (`_IO('d', 21)`) on its raw character device.
#[allow(unsafe_code)]
pub fn eject_disk(dev_node: &str) -> io::Result<()> {
    const DKIOCEJECT: libc::c_ulong = 0x2000_6415;
    let raw = if let Some(rest) = dev_node.strip_prefix("/dev/disk") {
        format!("/dev/rdisk{rest}")
    } else if dev_node.starts_with("/dev/rdisk") {
        dev_node.to_owned()
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unexpected disk device path: {dev_node}"),
        ));
    };
    let c_raw = CString::new(raw)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "device contains interior NUL"))?;
    // SAFETY: `c_raw` is a valid NUL-terminated C string; `open` returns an fd
    // or -1; `ioctl(DKIOCEJECT)` takes no extra argument; `close` closes the fd.
    let fd = unsafe { libc::open(c_raw.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::ioctl(fd, DKIOCEJECT) };
    let err = if rc == 0 {
        None
    } else {
        Some(io::Error::last_os_error())
    };
    unsafe { libc::close(fd) };
    match err {
        None => Ok(()),
        Some(e) => Err(e),
    }
}

/// Non-blocking kernel mount table listing (`getfsstat(..., MNT_NOWAIT)`) in
/// `/sbin/mount` line format (`<from> on <on> (<fs>)\n`), spawning no process.
#[allow(unsafe_code)]
pub fn mount_table_fast() -> io::Result<String> {
    // SAFETY: null buffer queries the current mount count without waiting.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let cap = (count as usize).saturating_add(16);
    let mut entries: Vec<std::mem::MaybeUninit<libc::statfs>> =
        vec![std::mem::MaybeUninit::zeroed(); cap];
    let bufsize = i32::try_from(cap.saturating_mul(std::mem::size_of::<libc::statfs>()))
        .map_err(|_| invalid("getfsstat buffer size"))?;
    // SAFETY: `entries` holds `bufsize` bytes of `libc::statfs`.
    let got = unsafe { libc::getfsstat(entries.as_mut_ptr().cast(), bufsize, libc::MNT_NOWAIT) };
    if got < 0 {
        return Err(io::Error::last_os_error());
    }
    let got = (got as usize).min(cap);
    let mut out = String::with_capacity(got * 96);
    for slot in &entries[..got] {
        // SAFETY: `getfsstat` initialized the first `got` entries.
        let st = unsafe { slot.assume_init_ref() };
        let from = c_char_lossy(&st.f_mntfromname);
        let on = c_char_lossy(&st.f_mntonname);
        let fs = c_char_lossy(&st.f_fstypename);
        out.push_str(&from);
        out.push_str(" on ");
        out.push_str(&on);
        out.push_str(" (");
        out.push_str(&fs);
        out.push_str(")\n");
    }
    Ok(out)
}

fn c_char_lossy(buf: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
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

/// One directory entry returned by [`read_dir_bulk`].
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

/// Reads every entry of `dir` along with its `stat` attributes in batched
/// `getattrlistbulk(2)` calls, avoiding per-entry `lstat(2)` syscalls.
pub fn read_dir_bulk(dir: &Path) -> io::Result<Vec<BulkEntry>> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut entries = Vec::new();
    read_dir_bulk_into(dir, &mut buf, &mut entries)?;
    Ok(entries)
}

/// Like [`read_dir_bulk`], reusing caller-owned scratch buffer `buf` and
/// output vector `entries` across directories to avoid per-directory allocations.
#[allow(unsafe_code)]
pub fn read_dir_bulk_into(
    dir: &Path,
    buf: &mut Vec<u8>,
    entries: &mut Vec<BulkEntry>,
) -> io::Result<()> {
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
    const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
    const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
    const FSOPT_NOFOLLOW: u64 = 0x1;
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    extern "C" {
        fn getattrlistbulk(
            dirfd: libc::c_int,
            attr_list: *mut AttrList,
            attr_buf: *mut libc::c_void,
            buffer_size: libc::size_t,
            options: u64,
        ) -> libc::c_int;
    }

    entries.clear();
    if buf.len() < 32 * 1024 {
        buf.resize(64 * 1024, 0);
    }

    let c_dir = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "dir contains interior NUL"))?;
    // SAFETY: `c_dir` is NUL-terminated; returned fd is closed on all exits.
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut al = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_CHGTIME
            | ATTR_CMN_ACCESSMASK
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: 0,
        fileattr: ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };
    let result = (|| -> io::Result<()> {
        loop {
            // SAFETY: `al` matches Darwin `struct attrlist` (24 bytes); `buf` is
            // writable for `buf.len()` bytes; `fd` is a valid open directory fd.
            let count = unsafe {
                getattrlistbulk(
                    fd,
                    &mut al,
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    FSOPT_NOFOLLOW,
                )
            };
            if count < 0 {
                return Err(io::Error::last_os_error());
            }
            if count == 0 {
                break;
            }
            let mut offset = 0usize;
            for _ in 0..count {
                let rec_len = read_u32_ne(buf, offset)? as usize;
                if rec_len < 24 || offset.saturating_add(rec_len) > buf.len() {
                    return Err(invalid("getattrlistbulk record length"));
                }
                let rec = &buf[offset..offset + rec_len];
                offset += rec_len;

                let ret_common = read_u32_ne(rec, 4)?;
                let ret_file = read_u32_ne(rec, 16)?;
                let mut cur = 24usize;

                let name = if ret_common & ATTR_CMN_NAME != 0 {
                    let data_off = read_i32_ne(rec, cur)?;
                    let data_len = read_u32_ne(rec, cur + 4)? as usize;
                    let start = cur
                        .checked_add_signed(data_off as isize)
                        .ok_or_else(|| invalid("getattrlistbulk name offset"))?;
                    let end = start.saturating_add(data_len);
                    if end > rec.len() {
                        return Err(invalid("getattrlistbulk name bounds"));
                    }
                    cur += 8;
                    let raw = &rec[start..end];
                    let trimmed = match raw.iter().position(|&b| b == 0) {
                        Some(nul) => &raw[..nul],
                        None => raw,
                    };
                    trimmed.to_vec()
                } else {
                    return Err(invalid("getattrlistbulk missing name"));
                };

                let kind = if ret_common & ATTR_CMN_OBJTYPE != 0 {
                    let raw_kind = read_u32_ne(rec, cur)?;
                    cur += 4;
                    match raw_kind {
                        VREG => BulkEntryKind::File,
                        VDIR => BulkEntryKind::Dir,
                        VLNK => BulkEntryKind::Symlink,
                        _ => BulkEntryKind::Other,
                    }
                } else {
                    return Err(invalid("getattrlistbulk missing objtype"));
                };

                let (mtime_sec, mtime_nsec) = if ret_common & ATTR_CMN_MODTIME != 0 {
                    let sec = read_i64_ne(rec, cur)?;
                    let nsec = read_i64_ne(rec, cur + 8)?;
                    cur += 16;
                    (sec, u32::try_from(nsec).unwrap_or(0))
                } else {
                    (0, 0)
                };

                let (ctime_sec, ctime_nsec) = if ret_common & ATTR_CMN_CHGTIME != 0 {
                    let sec = read_i64_ne(rec, cur)?;
                    let nsec = read_i64_ne(rec, cur + 8)?;
                    cur += 16;
                    (sec, u32::try_from(nsec).unwrap_or(0))
                } else {
                    (0, 0)
                };

                let mode = if ret_common & ATTR_CMN_ACCESSMASK != 0 {
                    let m = read_u32_ne(rec, cur)?;
                    cur += 4;
                    m & 0o7777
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
                    let sz = read_i64_ne(rec, cur)?;
                    u64::try_from(sz).unwrap_or(0)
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
        }
        Ok(())
    })();
    // SAFETY: `fd` was opened above and is closed once here.
    unsafe { libc::close(fd) };
    result
}

fn read_u32_ne(buf: &[u8], off: usize) -> io::Result<u32> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| invalid("bulk attr u32 bounds"))?;
    Ok(u32::from_ne_bytes(slice.try_into().unwrap()))
}

fn read_i32_ne(buf: &[u8], off: usize) -> io::Result<i32> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| invalid("bulk attr i32 bounds"))?;
    Ok(i32::from_ne_bytes(slice.try_into().unwrap()))
}

fn read_u64_ne(buf: &[u8], off: usize) -> io::Result<u64> {
    let slice = buf
        .get(off..off + 8)
        .ok_or_else(|| invalid("bulk attr u64 bounds"))?;
    Ok(u64::from_ne_bytes(slice.try_into().unwrap()))
}

fn read_i64_ne(buf: &[u8], off: usize) -> io::Result<i64> {
    let slice = buf
        .get(off..off + 8)
        .ok_or_else(|| invalid("bulk attr i64 bounds"))?;
    Ok(i64::from_ne_bytes(slice.try_into().unwrap()))
}
