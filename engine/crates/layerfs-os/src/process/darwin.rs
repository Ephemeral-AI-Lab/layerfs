//! macOS process facts and low-level Darwin filesystem syscalls.
//! Each fact is read once; nothing is retried. The mount table and a forced
//! unmount stay with the Sandbox driver (layerfs-project#112 split them from
//! this file), and DiskImages2 attach/probe lives in `darwin_di2.rs`.
use super::{
    darwin_parse::{
        cpath, from_info, invalid, mount_entry, parse_vol_stamp, run_term_hooks,
        visit_bulk_records, ApfsMountArgs, AttrList, BulkEntryRef, MountEntry, VolModStamp,
        ATTR_CMN_ACCESSMASK, ATTR_CMN_CHGTIME, ATTR_CMN_FILEID, ATTR_CMN_MODTIME, ATTR_CMN_NAME,
        ATTR_CMN_OBJTYPE, ATTR_CMN_RETURNED_ATTRS, ATTR_FILE_DATALENGTH, ATTR_VOL_DIRCOUNT,
        ATTR_VOL_FILECOUNT, ATTR_VOL_INFO,
    },
    Stat,
};
use nix::libc;
use std::{
    ffi::CString,
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::Path,
    sync::{
        atomic::{AtomicI32, Ordering},
        OnceLock,
    },
};

/// Wait for volume writeback completion (`SYNC_VOLUME_WAIT = 0x02` in macOS
/// SDK `<unistd.h>`).
const SYNC_VOLUME_WAIT: libc::c_int = 0x02;
const FSOPT_NOFOLLOW: u64 = 0x1;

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
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(size.min(buffer.len()))
}

/// Cached `kern.osproductversion` string (for example `"27.2.1"`).
pub(crate) fn product_version() -> io::Result<String> {
    static VERSION: OnceLock<Result<String, String>> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            let mut buf = [0u8; 64];
            let n = sysctl("kern.osproductversion", &mut buf).map_err(|e| e.to_string())?;
            let raw = buf[..n].split(|&b| b == 0).next().unwrap_or_default();
            let version = std::str::from_utf8(raw)
                .map_err(|_| "invalid UTF-8 in kern.osproductversion".to_owned())?
                .trim()
                .to_owned();
            if version.is_empty() {
                return Err("empty kern.osproductversion".to_owned());
            }
            Ok(version)
        })
        .clone()
        .map_err(|e| io::Error::other(e.as_str()))
}

/// State, process group and start time of `pid` from the kernel
/// (`proc_pidinfo`, `PROC_PIDTBSDINFO`); `NotFound` when no such process
/// exists.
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
    let rc = unsafe { sync_volume_np(c_path.as_ptr(), SYNC_VOLUME_WAIT) };
    match rc {
        0 => Ok(()),
        1.. => Err(io::Error::from_raw_os_error(rc)),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Moves the calling thread to the `utility` QoS class, below interactive
/// work for CPU and I/O; a refusal leaves the thread as it was.
#[allow(unsafe_code)]
pub fn utility_qos_this_thread() {
    // SAFETY: `pthread_set_qos_class_self_np` changes only the calling
    // thread's scheduling class and takes a valid class and a zero offset.
    let _ = unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
}

/// Copy-on-write clone `src` to `dst` on APFS (`clonefile(src, dst, 0)`).
#[allow(unsafe_code)]
pub fn clonefile(src: &Path, dst: &Path) -> io::Result<()> {
    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
            -> libc::c_int;
    }
    let c_src = cpath(src)?;
    let c_dst = cpath(dst)?;
    // SAFETY: `c_src` and `c_dst` are valid NUL-terminated C strings alive for the call.
    let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

const APFS_BASE_MOUNT_FLAGS: libc::c_int =
    libc::MNT_DONTBROWSE | libc::MNT_NOATIME | libc::MNT_IGNORE_OWNERSHIP | libc::MNT_ASYNC;

#[allow(unsafe_code)]
fn apfs_mount_call(c_mnt: &CString, flags: libc::c_int, mut args: ApfsMountArgs) -> io::Result<()> {
    // SAFETY: `"apfs\0"`, `c_mnt`, and `args` are valid and alive for `mount(2)`.
    let rc = unsafe {
        libc::mount(
            c"apfs".as_ptr(),
            c_mnt.as_ptr(),
            flags,
            (&mut args as *mut ApfsMountArgs).cast(),
        )
    };
    (rc == 0).then_some(()).ok_or_else(io::Error::last_os_error)
}

/// Mounts `vol_dev` at `mount_point` via `mount(2)` without `MNT_AUTOMOUNTED`.
pub fn mount_apfs_volume(
    vol_dev: &str,
    mount_point: &Path,
    union_first: bool,
    clear_union: bool,
) -> io::Result<()> {
    let real_mnt = std::fs::canonicalize(mount_point)?;
    let c_vol = CString::new(vol_dev)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "device contains NUL"))?;
    let flags = APFS_BASE_MOUNT_FLAGS | if union_first { libc::MNT_UNION } else { 0 };
    apfs_mount_call(
        &cpath(&real_mnt)?,
        flags,
        ApfsMountArgs::new(c_vol.as_ptr(), flags, 1),
    )?;
    if union_first && clear_union {
        std::thread::sleep(std::time::Duration::from_millis(12));
        let _ = clear_apfs_union_at(&real_mnt);
    }
    Ok(())
}

/// Clears `MNT_UNION` on a mounted APFS volume via in-place `MNT_UPDATE`.
pub fn clear_apfs_union_at(mount_point: &Path) -> io::Result<()> {
    let flags = libc::MNT_UPDATE | APFS_BASE_MOUNT_FLAGS;
    apfs_mount_call(
        &cpath(mount_point)?,
        flags,
        ApfsMountArgs::new(std::ptr::null(), flags, 0),
    )
}

/// Mounts a file system of type `fstype` at `dir` with `flags` through
/// `mount(2)`, passing `data` as its type-specific argument block (for
/// `nfs`, the XDR-encoded `NFS_ARGSVERSION_XDR` arguments `mount_nfs` hands
/// the kernel).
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
    // reads the argument block within the length it declares.
    let rc = unsafe {
        libc::mount(
            c_type.as_ptr(),
            c_dir.as_ptr(),
            flags,
            data.as_mut_ptr().cast(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Unmounts `path` directly via `unmount(2)` (`MNT_FORCE` when `force` is true).
#[allow(unsafe_code)]
pub fn unmount_path(path: &Path, force: bool) -> io::Result<()> {
    let c_path = cpath(path)?;
    let flags = if force { libc::MNT_FORCE } else { 0 };
    // SAFETY: `c_path` is a valid NUL-terminated C string alive for the call.
    let rc = unsafe { libc::unmount(c_path.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// `DKIOCEJECT` (`_IO('d', 21)`) on the raw character device `raw`, reached
/// only through [`super::darwin_eject::eject_disk`] once nothing backed by
/// the disk is mounted.
#[allow(unsafe_code)]
pub(super) fn dkioc_eject(raw: &str) -> io::Result<()> {
    const DKIOCEJECT: libc::c_ulong = 0x2000_6415;
    let c_raw = CString::new(raw)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "device contains interior NUL"))?;
    // SAFETY: `c_raw` is a valid NUL-terminated C string; `open` returns an fd
    // or -1; `ioctl(DKIOCEJECT)` takes no extra argument; `close` closes the fd.
    let fd = unsafe { libc::open(c_raw.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::ioctl(fd, DKIOCEJECT) };
    let err = (rc != 0).then(io::Error::last_os_error);
    unsafe { libc::close(fd) };
    match err {
        None => Ok(()),
        Some(e) => Err(e),
    }
}

/// Non-blocking structured kernel mount table (`getfsstat(..., MNT_NOWAIT)`),
/// growing the buffer until all mounts fit so concurrent mounts never truncate.
#[allow(unsafe_code)]
pub fn mount_entries() -> io::Result<Vec<MountEntry>> {
    let mut spare = 16usize;
    loop {
        // SAFETY: null buffer queries the current mount count without waiting.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let cap = (count as usize).saturating_add(spare);
        let mut entries: Vec<std::mem::MaybeUninit<libc::statfs>> =
            vec![std::mem::MaybeUninit::zeroed(); cap];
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
                    // SAFETY: `getfsstat` initialized these entries; `fsid_t` is `[i32; 2]`.
                    let st = unsafe { slot.assume_init_ref() };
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
#[allow(unsafe_code)]
pub fn open_dir_fd(dir: &Path) -> io::Result<OwnedFd> {
    let c_dir = cpath(dir)?;
    // SAFETY: `c_dir` is NUL-terminated; returned fd is wrapped in `OwnedFd`.
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened valid file descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Opens child directory `name` relative to `parent_fd` via `openat(2)`.
#[allow(unsafe_code)]
pub fn open_dir_at(parent_fd: RawFd, name: &[u8]) -> io::Result<OwnedFd> {
    let c_name = CString::new(name).map_err(|_| invalid("directory name contains NUL"))?;
    // SAFETY: `c_name` is NUL-terminated; returned fd is wrapped in `OwnedFd`.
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
    // SAFETY: `fd` is a newly opened valid file descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Reads the target of symlink `name` relative to `parent_fd` via `readlinkat(2)`.
#[allow(unsafe_code)]
pub fn readlink_at(parent_fd: RawFd, name: &[u8]) -> io::Result<Vec<u8>> {
    let c_name = CString::new(name).map_err(|_| invalid("symlink name contains NUL"))?;
    let mut cap = 256usize;
    loop {
        let mut buf = vec![0u8; cap];
        // SAFETY: `c_name` is NUL-terminated and `buf` is writable for `cap` bytes.
        let n =
            unsafe { libc::readlinkat(parent_fd, c_name.as_ptr(), buf.as_mut_ptr().cast(), cap) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let len = n as usize;
        if len < cap {
            buf.truncate(len);
            return Ok(buf);
        }
        cap = cap.saturating_mul(2).min(64 * 1024);
        if len >= 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "symlink target exceeds 64 KiB",
            ));
        }
    }
}

/// Enables kernel sequential read-ahead (`F_RDAHEAD`) on `file`.
#[allow(unsafe_code)]
pub fn enable_readahead(file: &std::fs::File) {
    // SAFETY: `file` owns a valid open descriptor; `F_RDAHEAD` takes an integer flag.
    let _ = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_RDAHEAD, 1) };
}

/// Streams every entry of an already-open directory descriptor via
/// `getattrlistbulk(2)` without allocating per-entry filename buffers.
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

/// Reads the volume modification timestamp and object counts for `path` in ~15 µs.
#[allow(unsafe_code)]
pub fn volume_mod_stamp(path: &Path) -> io::Result<VolModStamp> {
    extern "C" {
        fn getattrlist(
            path: *const libc::c_char,
            attrlist: *mut AttrList,
            attrbuf: *mut libc::c_void,
            attrbufsize: libc::size_t,
            options: libc::c_ulong,
        ) -> libc::c_int;
    }
    let c_path = cpath(path)?;
    let mut al = AttrList::new(
        ATTR_CMN_MODTIME,
        ATTR_VOL_INFO | ATTR_VOL_FILECOUNT | ATTR_VOL_DIRCOUNT,
        0,
    );
    let mut buf = [0u8; 32];
    // SAFETY: `c_path`, `al`, and `buf` are valid for the duration of `getattrlist(2)`.
    let rc = unsafe {
        getattrlist(
            c_path.as_ptr(),
            &mut al,
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    parse_vol_stamp(&buf)
}

/// Returns `(offset, len)` non-hole data extents of a sparse file via
/// `lseek(SEEK_DATA / SEEK_HOLE)`.
#[allow(unsafe_code)]
pub fn sparse_data_extents(file: &std::fs::File) -> io::Result<Vec<(u64, u64)>> {
    let fd = file.as_raw_fd();
    let total = file.metadata()?.len() as libc::off_t;
    let mut extents = Vec::new();
    let mut cur: libc::off_t = 0;
    while cur < total {
        // SAFETY: `fd` is an open descriptor owned by `file`.
        let data = unsafe { libc::lseek(fd, cur, libc::SEEK_DATA) };
        if data < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            return Err(err);
        }
        // SAFETY: `fd` is an open descriptor owned by `file`.
        let hole = unsafe { libc::lseek(fd, data, libc::SEEK_HOLE) };
        let end = if hole < 0 { total } else { hole.min(total) };
        if end > data {
            extents.push((data as u64, (end - data) as u64));
        }
        cur = end;
    }
    Ok(extents)
}

static TERM_PIPE_WR: AtomicI32 = AtomicI32::new(-1);
static TERM_INSTALLED: OnceLock<()> = OnceLock::new();

#[allow(unsafe_code)]
extern "C" fn term_signal_handler(_sig: libc::c_int) {
    let fd = TERM_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        // SAFETY: `write(2)` on a non-blocking pipe fd is async-signal-safe.
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
        }
    }
}

#[allow(unsafe_code)]
pub(super) fn ensure_term_handler() {
    TERM_INSTALLED.get_or_init(|| {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return;
        }
        // SAFETY: both pipe fds are valid; set FD_CLOEXEC and O_NONBLOCK on writer.
        unsafe {
            libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            let fl = libc::fcntl(fds[1], libc::F_GETFL);
            if fl >= 0 {
                libc::fcntl(fds[1], libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }
        TERM_PIPE_WR.store(fds[1], Ordering::Release);
        let read_fd = fds[0];
        let _ = std::thread::Builder::new()
            .name("layerfs-term-cleanup".into())
            .spawn(move || {
                let mut byte = 0u8;
                loop {
                    // SAFETY: `read_fd` stays open for the lifetime of the process.
                    let n = unsafe { libc::read(read_fd, (&mut byte as *mut u8).cast(), 1) };
                    if n > 0 {
                        break;
                    }
                    if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    return;
                }
                run_term_hooks();
                // SAFETY: restore default SIGTERM disposition and re-raise SIGTERM.
                unsafe {
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    libc::raise(libc::SIGTERM);
                }
            });
        // SAFETY: install async-signal-safe SIGTERM handler only if currently SIG_DFL.
        unsafe {
            let mut prev: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGTERM, std::ptr::null(), &mut prev) == 0
                && prev.sa_sigaction == libc::SIG_DFL
            {
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = term_signal_handler as *const () as usize;
                act.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut act.sa_mask);
                libc::sigaction(libc::SIGTERM, &act, std::ptr::null_mut());
            }
        }
    });
}
