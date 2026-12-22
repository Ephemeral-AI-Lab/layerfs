//! macOS process facts and low-level Darwin filesystem syscalls.
//!
//! `ps` is setuid root, which a Seatbelt-sandboxed caller may not execute, so
//! process facts use `proc_pidinfo` and `sysctlbyname`. Mount-table reads,
//! checked unmounts, and in-process NFS mounts use `getfsstat(2)`,
//! `unmount(2)`, and `mount(2)`. Each fact is read once; nothing is retried.
use super::{
    darwin_parse::{
        cpath, from_info, invalid, mount_entry, visit_bulk_records, AttrList, BulkEntryRef,
        MountEntry, ATTR_CMN_ACCESSMASK, ATTR_CMN_CHGTIME, ATTR_CMN_FILEID, ATTR_CMN_MODTIME,
        ATTR_CMN_NAME, ATTR_CMN_OBJTYPE, ATTR_CMN_RETURNED_ATTRS, ATTR_FILE_DATALENGTH,
    },
    Stat,
};
use nix::libc;
use std::{
    ffi::CString,
    io,
    os::{
        fd::{FromRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

const SYNC_VOLUME_WAIT: libc::c_int = 0x02;
const FSOPT_NOFOLLOW: u64 = 0x1;

fn errno_ok(rc: libc::c_int) -> io::Result<()> {
    (rc == 0).then_some(()).ok_or_else(io::Error::last_os_error)
}

/// The value of kernel variable `name` into `buffer` (`sysctlbyname`), or
/// its failure; answers how many bytes the kernel wrote.
#[allow(unsafe_code)]
pub(super) fn sysctl(name: &str, buffer: &mut [u8]) -> io::Result<usize> {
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
    errno_ok(rc)?;
    Ok(size.min(buffer.len()))
}

/// State, process group and start time of `pid` from the kernel
/// (`proc_pidinfo`, `PROC_PIDTBSDINFO`); `NotFound` when no such process
/// exists.
#[allow(unsafe_code)]
pub fn stat(pid: u32) -> io::Result<Stat> {
    let id = i32::try_from(pid).map_err(|_| invalid("process id width"))?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer is a `proc_bsdinfo` of exactly `size` bytes.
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
            Some(libc::ESRCH | 0) | None => io::Error::from(io::ErrorKind::NotFound),
            _ => error,
        });
    }
    if got != size {
        return Err(invalid("proc_bsdinfo size"));
    }
    // SAFETY: `proc_pidinfo` returned `size`, so all bytes of `info` were
    // initialized by the kernel.
    let info = unsafe { info.assume_init() };
    if info.pbi_pid != pid {
        return Err(invalid("proc_bsdinfo pid"));
    }
    Ok(from_info(&info))
}

/// Every process now, with its stat (`proc_listallpids`); a process that
/// ends or is not readable between the listing and its read is left out.
#[allow(unsafe_code)]
pub fn processes() -> io::Result<Vec<(u32, Stat)>> {
    // SAFETY: a null buffer with size 0 asks only for the current PID count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut pids = vec![0 as libc::pid_t; count as usize + 64];
    let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: `pids` holds `bytes` bytes of `libc::pid_t`.
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if listed < 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate((listed as usize).min(pids.len()));
    Ok(pids
        .into_iter()
        .filter(|&pid| pid > 0)
        .filter_map(|pid| stat(pid as u32).ok().map(|s| (pid as u32, s)))
        .collect())
}

/// Flush buffered writes on the volume containing `path` and wait for
/// completion (`sync_volume_np(path, SYNC_VOLUME_WAIT)`).
#[allow(unsafe_code)]
pub fn sync_volume_wait(path: &Path) -> io::Result<()> {
    extern "C" {
        fn sync_volume_np(path: *const libc::c_char, flags: libc::c_int) -> libc::c_int;
    }
    let c_path = cpath(path)?;
    // SAFETY: `c_path` is a valid NUL-terminated C string alive for the call,
    // and `SYNC_VOLUME_WAIT` is the documented wait flag for `sync_volume_np`.
    match unsafe { sync_volume_np(c_path.as_ptr(), SYNC_VOLUME_WAIT) } {
        0 => Ok(()),
        rc @ 1.. => Err(io::Error::from_raw_os_error(rc)),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Mounts a file system of type `fstype` at `dir` with `flags` and `data`.
#[allow(unsafe_code)]
pub fn mount_with_data(
    fstype: &str,
    dir: &Path,
    flags: libc::c_int,
    data: &mut [u8],
) -> io::Result<()> {
    let c_type = CString::new(fstype)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "type contains NUL"))?;
    let c_dir = cpath(dir)?;
    // SAFETY: `c_type` and `c_dir` are valid NUL-terminated strings and
    // `data` is a live, writable buffer, all alive for the call; the kernel
    // reads the type-specific argument block according to its header/length.
    errno_ok(unsafe {
        libc::mount(
            c_type.as_ptr(),
            c_dir.as_ptr(),
            flags,
            data.as_mut_ptr().cast(),
        )
    })
}

/// Unmounts `path` directly via `unmount(2)` (`MNT_FORCE` when `force` is true).
#[allow(unsafe_code)]
pub(super) fn unmount_path(path: &Path, force: bool) -> io::Result<()> {
    let c_path = cpath(path)?;
    // SAFETY: `c_path` is a valid NUL-terminated C string alive for the call.
    errno_ok(unsafe { libc::unmount(c_path.as_ptr(), if force { libc::MNT_FORCE } else { 0 }) })
}

/// Non-blocking structured kernel mount table (`getfsstat(..., MNT_NOWAIT)`).
#[allow(unsafe_code)]
pub fn mount_entries() -> io::Result<Vec<MountEntry>> {
    let mut spare = 16usize;
    loop {
        // SAFETY: a null buffer with size 0 queries the current mount count without waiting.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let cap = (count as usize).saturating_add(spare);
        let mut entries = vec![std::mem::MaybeUninit::<libc::statfs>::zeroed(); cap];
        let bufsize = i32::try_from(cap.saturating_mul(std::mem::size_of::<libc::statfs>()))
            .map_err(|_| invalid("getfsstat buffer size"))?;
        // SAFETY: `entries` holds `bufsize` bytes of `libc::statfs`.
        let got =
            unsafe { libc::getfsstat(entries.as_mut_ptr().cast(), bufsize, libc::MNT_NOWAIT) };
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        let got = got as usize;
        if got < cap || cap >= (1 << 20) {
            return Ok(entries[..got.min(cap)]
                .iter()
                .map(|slot| {
                    // SAFETY: `getfsstat` initialized the first `got` entries.
                    let st = unsafe { slot.assume_init_ref() };
                    // SAFETY: Darwin `libc::fsid_t` (`struct fsid { int32_t val[2]; }`) has the same layout as `[i32; 2]`.
                    mount_entry(st, unsafe {
                        std::mem::transmute::<libc::fsid_t, [i32; 2]>(st.f_fsid)
                    })
                })
                .collect());
        }
        spare = spare.saturating_mul(2);
    }
}

/// Opens `dir` as a non-followed directory descriptor (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`).
pub fn open_dir_fd(dir: &Path) -> io::Result<OwnedFd> {
    open_dir_at(libc::AT_FDCWD, dir.as_os_str().as_bytes())
}

/// Opens child directory `name` relative to `parent_fd` via `openat(2)`.
#[allow(unsafe_code)]
pub fn open_dir_at(parent_fd: RawFd, name: &[u8]) -> io::Result<OwnedFd> {
    let c_name = CString::new(name).map_err(|_| invalid("directory name contains NUL"))?;
    // SAFETY: `c_name` is NUL-terminated and alive for the call; `parent_fd` is
    // `AT_FDCWD` or an open directory descriptor.
    let fd = unsafe {
        libc::openat(
            parent_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd >= 0` is a newly opened descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Streams every entry of an already-open directory descriptor via `getattrlistbulk(2)`.
#[allow(unsafe_code)]
pub fn visit_dir_bulk_fd<E>(
    fd: RawFd,
    buf: &mut Vec<u8>,
    mut on_entry: impl FnMut(BulkEntryRef<'_>) -> Result<(), E>,
) -> Result<Result<(), E>, io::Error> {
    extern "C" {
        fn getattrlistbulk(
            dirfd: libc::c_int,
            attr_list: *mut AttrList,
            attr_buf: *mut libc::c_void,
            buffer_size: libc::size_t,
            options: u64,
        ) -> libc::c_int;
    }
    if buf.len() < 32 * 1024 {
        buf.resize(64 * 1024, 0);
    }
    let mut al = AttrList::new(
        ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_CHGTIME
            | ATTR_CMN_ACCESSMASK
            | ATTR_CMN_FILEID,
        0,
        ATTR_FILE_DATALENGTH,
    );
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
        if let Err(err) = visit_bulk_records(buf, count as usize, &mut on_entry)? {
            return Ok(Err(err));
        }
    }
    Ok(Ok(()))
}
