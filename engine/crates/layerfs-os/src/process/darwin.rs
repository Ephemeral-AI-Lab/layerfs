//! macOS process facts and low-level Darwin filesystem/DiskImages2 syscalls.
//! Each fact is read once; nothing is retried. The mount table and a forced
//! unmount stay with the Sandbox driver (layerfs-project#112 split them from
//! this file).
pub use super::darwin_parse::{
    boot, read_dir_bulk, read_dir_bulk_fd, read_dir_bulk_into, register_term_cleanup, set_mtime_fd,
    set_mtime_nofollow, unregister_term_cleanup, BulkEntry, BulkEntryKind, BulkEntryRef,
    VolModStamp,
};
use super::{
    darwin_parse::{
        c_char_lossy, cpath, from_info, invalid, parse_vol_stamp, run_term_hooks,
        visit_bulk_records, ApfsMountArgs, AttrList, ATTR_CMN_ACCESSMASK, ATTR_CMN_CHGTIME,
        ATTR_CMN_FILEID, ATTR_CMN_MODTIME, ATTR_CMN_NAME, ATTR_CMN_OBJTYPE,
        ATTR_CMN_RETURNED_ATTRS, ATTR_FILE_DATALENGTH, ATTR_VOL_DIRCOUNT, ATTR_VOL_FILECOUNT,
        ATTR_VOL_INFO,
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

/// Mounts `vol_dev` (`/dev/diskNsM`) at `mount_point` directly via `mount(2)`
/// (`nobrowse,noatime,noowners,async[,union]`). When
/// `union_first && clear_union`, holds the `MNT_UNION` window for 12 ms so
/// `fseventsd` permanently skips the volume before clearing `MNT_UNION` via
/// in-process `MNT_UPDATE`.
#[allow(unsafe_code)]
pub fn mount_apfs_volume(
    vol_dev: &str,
    mount_point: &Path,
    union_first: bool,
    clear_union: bool,
) -> io::Result<()> {
    let real_mnt = std::fs::canonicalize(mount_point)?;
    let c_mnt = cpath(&real_mnt)?;
    let c_vol = CString::new(vol_dev)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "device contains NUL"))?;
    // Never set MNT_AUTOMOUNTED: coreservicesd retains FileIDTree entries on unmount/eject and aborts on dev_t reuse.
    let base_flags =
        libc::MNT_DONTBROWSE | libc::MNT_NOATIME | libc::MNT_IGNORE_OWNERSHIP | libc::MNT_ASYNC;
    let init_flags = if union_first {
        base_flags | libc::MNT_UNION
    } else {
        base_flags
    };
    let mut args = ApfsMountArgs::new(c_vol.as_ptr(), init_flags, 1);
    // SAFETY: `"apfs\0"`, `c_mnt`, `c_vol`, and `args` are valid and alive for `mount(2)`.
    let rc = unsafe {
        libc::mount(
            c"apfs".as_ptr(),
            c_mnt.as_ptr(),
            init_flags,
            (&mut args as *mut ApfsMountArgs).cast(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if union_first && clear_union {
        std::thread::sleep(std::time::Duration::from_millis(12));
        clear_apfs_union(&c_mnt, base_flags);
    }
    Ok(())
}

#[allow(unsafe_code)]
fn clear_apfs_union(c_mnt: &CString, base_flags: libc::c_int) {
    let upd_flags = libc::MNT_UPDATE | base_flags;
    let mut upd = ApfsMountArgs::new(std::ptr::null(), upd_flags, 0);
    // SAFETY: `c_mnt` and `upd` are valid for the in-place `MNT_UPDATE` `mount(2)`.
    unsafe {
        let _ = libc::mount(
            c"apfs".as_ptr(),
            c_mnt.as_ptr(),
            upd_flags,
            (&mut upd as *mut ApfsMountArgs).cast(),
        );
    }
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
        out.push_str(&c_char_lossy(&st.f_mntfromname));
        out.push_str(" on ");
        out.push_str(&c_char_lossy(&st.f_mntonname));
        out.push_str(" (");
        out.push_str(&c_char_lossy(&st.f_fstypename));
        out.push_str(")\n");
    }
    Ok(out)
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

type Ptr = *mut libc::c_void;
type CPtr = *const libc::c_void;

#[allow(unsafe_code)]
struct Di2Symbols {
    objc_get_class: unsafe extern "C" fn(*const libc::c_char) -> Ptr,
    sel_register: unsafe extern "C" fn(*const libc::c_char) -> Ptr,
    objc_msg_send: CPtr,
    pool_push: unsafe extern "C" fn() -> Ptr,
    pool_pop: unsafe extern "C" fn(Ptr),
    io_service_matching: unsafe extern "C" fn(*const libc::c_char) -> Ptr,
    io_get_matching: unsafe extern "C" fn(u32, Ptr, *mut u32) -> i32,
    io_iter_next: unsafe extern "C" fn(u32) -> u32,
    io_create_prop: unsafe extern "C" fn(u32, CPtr, CPtr, u32) -> Ptr,
    io_get_parent: unsafe extern "C" fn(u32, *const libc::c_char, *mut u32) -> i32,
    io_retain: unsafe extern "C" fn(u32) -> i32,
    io_release: unsafe extern "C" fn(u32) -> i32,
    cf_str_create: unsafe extern "C" fn(CPtr, *const libc::c_char, u32) -> Ptr,
    cf_str_get: unsafe extern "C" fn(CPtr, *mut libc::c_char, isize, u32) -> u8,
    cf_release: unsafe extern "C" fn(CPtr),
    cf_dict_has: unsafe extern "C" fn(CPtr, CPtr) -> u8,
    da_session: unsafe extern "C" fn(CPtr) -> Ptr,
    da_disk: unsafe extern "C" fn(CPtr, CPtr, *const libc::c_char) -> Ptr,
    da_describe: unsafe extern "C" fn(CPtr) -> Ptr,
    da_volume_path: CPtr,
}

// SAFETY: loaded dynamic library symbols are immutable process-wide addresses.
#[allow(unsafe_code)]
unsafe impl Send for Di2Symbols {}
#[allow(unsafe_code)]
unsafe impl Sync for Di2Symbols {}

/// `dlopen(path)` of a system library, or what failed.
#[allow(unsafe_code)]
fn open_lib(path: &str) -> Result<Ptr, String> {
    let c = CString::new(path).map_err(|_| path.to_owned())?;
    // SAFETY: `c` is NUL-terminated; a system library handle is never closed.
    let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    (!h.is_null())
        .then_some(h)
        .ok_or_else(|| format!("dlopen {path}"))
}

/// `dlsym(handle, name)`, or what failed.
#[allow(unsafe_code)]
fn sym(handle: Ptr, name: &str) -> Result<Ptr, String> {
    let c = CString::new(name).map_err(|_| name.to_owned())?;
    // SAFETY: `handle` came from `open_lib` and `c` is NUL-terminated.
    let p = unsafe { libc::dlsym(handle, c.as_ptr()) };
    (!p.is_null())
        .then_some(p)
        .ok_or_else(|| format!("dlsym {name}"))
}

#[allow(unsafe_code, clippy::missing_transmute_annotations)]
fn di2_symbols() -> io::Result<&'static Di2Symbols> {
    static SYMS: OnceLock<Result<Di2Symbols, String>> = OnceLock::new();
    SYMS.get_or_init(|| unsafe {
        let objc = open_lib("/usr/lib/libobjc.A.dylib")?;
        let _ = open_lib("/System/Library/Frameworks/Foundation.framework/Foundation")?;
        let cf = open_lib("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")?;
        let iok = open_lib("/System/Library/Frameworks/IOKit.framework/IOKit")?;
        let _ = open_lib("/System/Library/PrivateFrameworks/DiskImages2.framework/DiskImages2")?;
        let da = open_lib("/System/Library/Frameworks/DiskArbitration.framework/DiskArbitration")?;
        let da_volume_path = *sym(da, "kDADiskDescriptionVolumePathKey")?.cast::<CPtr>();
        Ok(Di2Symbols {
            objc_get_class: std::mem::transmute(sym(objc, "objc_getClass")?),
            sel_register: std::mem::transmute(sym(objc, "sel_registerName")?),
            objc_msg_send: sym(objc, "objc_msgSend")?.cast_const(),
            pool_push: std::mem::transmute(sym(objc, "objc_autoreleasePoolPush")?),
            pool_pop: std::mem::transmute(sym(objc, "objc_autoreleasePoolPop")?),
            io_service_matching: std::mem::transmute(sym(iok, "IOServiceMatching")?),
            io_get_matching: std::mem::transmute(sym(iok, "IOServiceGetMatchingServices")?),
            io_iter_next: std::mem::transmute(sym(iok, "IOIteratorNext")?),
            io_create_prop: std::mem::transmute(sym(iok, "IORegistryEntryCreateCFProperty")?),
            io_get_parent: std::mem::transmute(sym(iok, "IORegistryEntryGetParentEntry")?),
            io_retain: std::mem::transmute(sym(iok, "IOObjectRetain")?),
            io_release: std::mem::transmute(sym(iok, "IOObjectRelease")?),
            cf_str_create: std::mem::transmute(sym(cf, "CFStringCreateWithCString")?),
            cf_str_get: std::mem::transmute(sym(cf, "CFStringGetCString")?),
            cf_release: std::mem::transmute(sym(cf, "CFRelease")?),
            cf_dict_has: std::mem::transmute(sym(cf, "CFDictionaryContainsKey")?),
            da_session: std::mem::transmute(sym(da, "DASessionCreate")?),
            da_disk: std::mem::transmute(sym(da, "DADiskCreateFromBSDName")?),
            da_describe: std::mem::transmute(sym(da, "DADiskCopyDescription")?),
            da_volume_path,
        })
    })
    .as_ref()
    .map_err(|e| io::Error::other(e.clone()))
}

/// Attaches a local disk image path or `http://` URL via in-process
/// `DiskImages2.framework` (`autoMount = NO`) with optional local shadow file.
/// When `find_apfs_volume` is true, also resolves the synthesized APFS volume
/// device via IOKit (`~1-3 ms`), returning `(whole_dev, Some(vol_dev))`.
#[allow(unsafe_code, clippy::missing_transmute_annotations)]
pub fn di2_attach(
    target: &str,
    shadow: Option<&Path>,
    find_apfs_volume: bool,
) -> io::Result<(String, Option<String>)> {
    let s = di2_symbols()?;
    let c_target = CString::new(target)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "target contains NUL"))?;
    let c_shadow = shadow.map(cpath).transpose()?;

    // SAFETY: All Objective-C classes, selectors, and signatures match macOS
    // DiskImages2.framework / Foundation ABI.
    let whole_bsd = unsafe {
        let pool = (s.pool_push)();
        let cls = |n: &[u8]| (s.objc_get_class)(n.as_ptr().cast());
        let sel = |n: &[u8]| (s.sel_register)(n.as_ptr().cast());
        let m0: unsafe extern "C" fn(Ptr, Ptr) -> Ptr = std::mem::transmute(s.objc_msg_send);
        let m1: unsafe extern "C" fn(Ptr, Ptr, Ptr) -> Ptr = std::mem::transmute(s.objc_msg_send);
        let m1c: unsafe extern "C" fn(Ptr, Ptr, *const libc::c_char) -> Ptr =
            std::mem::transmute(s.objc_msg_send);
        let mb: unsafe extern "C" fn(Ptr, Ptr, i8) = std::mem::transmute(s.objc_msg_send);
        let mu64: unsafe extern "C" fn(Ptr, Ptr, u64) = std::mem::transmute(s.objc_msg_send);
        let mv: unsafe extern "C" fn(Ptr, Ptr) = std::mem::transmute(s.objc_msg_send);
        let mi2: unsafe extern "C" fn(Ptr, Ptr, Ptr, *mut Ptr) -> Ptr =
            std::mem::transmute(s.objc_msg_send);
        let mi3: unsafe extern "C" fn(Ptr, Ptr, Ptr, Ptr, *mut Ptr) -> Ptr =
            std::mem::transmute(s.objc_msg_send);
        let matt: unsafe extern "C" fn(Ptr, Ptr, Ptr, *mut Ptr, *mut Ptr) -> i8 =
            std::mem::transmute(s.objc_msg_send);
        let mutf: unsafe extern "C" fn(Ptr, Ptr) -> *const libc::c_char =
            std::mem::transmute(s.objc_msg_send);

        let (ns_str, ns_url, ns_arr) = (cls(b"NSString\0"), cls(b"NSURL\0"), cls(b"NSArray\0"));
        let (di2_cls, params_cls) = (cls(b"DiskImages2\0"), cls(b"DIAttachParams\0"));
        let res = (|| -> io::Result<String> {
            if di2_cls.is_null() || params_cls.is_null() {
                return Err(io::Error::other("DiskImages2 classes unavailable"));
            }
            let t_ns = m1c(ns_str, sel(b"stringWithUTF8String:\0"), c_target.as_ptr());
            let url = if target.starts_with("http://") || target.starts_with("https://") {
                m1(ns_url, sel(b"URLWithString:\0"), t_ns)
            } else {
                m1(ns_url, sel(b"fileURLWithPath:\0"), t_ns)
            };
            if url.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid image URL",
                ));
            }
            let (mut err, mut handle) = (std::ptr::null_mut(), std::ptr::null_mut());
            let alloc = m0(params_cls, sel(b"alloc\0"));
            let params = if let Some(ref sh) = c_shadow {
                let sh_ns = m1c(ns_str, sel(b"stringWithUTF8String:\0"), sh.as_ptr());
                let sh_url = m1(ns_url, sel(b"fileURLWithPath:\0"), sh_ns);
                let arr = m1(ns_arr, sel(b"arrayWithObject:\0"), sh_url);
                mi3(
                    alloc,
                    sel(b"initWithURL:shadowURLs:error:\0"),
                    url,
                    arr,
                    &mut err,
                )
            } else {
                mi2(alloc, sel(b"initWithURL:error:\0"), url, &mut err)
            };
            if params.is_null() {
                return Err(io::Error::other(ns_err_text(err, m0, mutf, sel)));
            }
            mb(params, sel(b"setAutoMount:\0"), 0);
            mb(params, sel(b"setOnDiskCache:\0"), 0);
            if target.starts_with("http://") || target.starts_with("https://") {
                mu64(params, sel(b"setBlockSize:\0"), 4096);
                mu64(params, sel(b"setCommandSize:\0"), 4 * 1024 * 1024);
            }
            let ok = matt(
                di2_cls,
                sel(b"attachWithParams:handle:error:\0"),
                params,
                &mut handle,
                &mut err,
            );
            mv(params, sel(b"release\0"));
            if ok == 0 || handle.is_null() {
                return Err(io::Error::other(ns_err_text(err, m0, mutf, sel)));
            }
            let bsd = m0(handle, sel(b"BSDName\0"));
            let ptr = if bsd.is_null() {
                std::ptr::null()
            } else {
                mutf(bsd, sel(b"UTF8String\0"))
            };
            if ptr.is_null() {
                return Err(io::Error::other("DiskImages2 returned nil BSDName"));
            }
            Ok(std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned())
        })();
        (s.pool_pop)(pool);
        res
    }?;

    let whole_dev = format!("/dev/{whole_bsd}");
    if !find_apfs_volume {
        return Ok((whole_dev, None));
    }
    match iokit_find_apfs_volume(s, &whole_bsd) {
        Some(vol_bsd) => Ok((whole_dev, Some(format!("/dev/{vol_bsd}")))),
        None => {
            let _ = super::darwin_eject::eject_disk(&whole_dev);
            Err(io::Error::other(format!(
                "IOKit found no APFS volume for {whole_dev}"
            )))
        }
    }
}

#[allow(unsafe_code)]
unsafe fn ns_err_text(
    err: Ptr,
    m0: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    mutf: unsafe extern "C" fn(Ptr, Ptr) -> *const libc::c_char,
    sel: impl Fn(&[u8]) -> Ptr,
) -> String {
    let desc = if err.is_null() {
        std::ptr::null_mut()
    } else {
        m0(err, sel(b"description\0"))
    };
    let ptr = if desc.is_null() {
        std::ptr::null()
    } else {
        mutf(desc, sel(b"UTF8String\0"))
    };
    if ptr.is_null() {
        "DiskImages2 attach failed".to_owned()
    } else {
        std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
    }
}

#[allow(unsafe_code)]
fn iokit_find_apfs_volume(s: &Di2Symbols, whole_bsd: &str) -> Option<String> {
    const UTF8: u32 = 0x0800_0100;
    // SAFETY: IOKit / CoreFoundation handles are retained and released in pairs.
    unsafe {
        let key = (s.cf_str_create)(std::ptr::null(), c"BSD Name".as_ptr(), UTF8);
        if key.is_null() {
            return None;
        }
        let mut found = None;
        for attempt in 0..2000u32 {
            let matching = (s.io_service_matching)(c"AppleAPFSVolume".as_ptr());
            let mut iter: u32 = 0;
            if !matching.is_null() && (s.io_get_matching)(0, matching, &mut iter) == 0 {
                loop {
                    let vol = (s.io_iter_next)(iter);
                    if vol == 0 {
                        break;
                    }
                    if io_within(s, vol, key, whole_bsd) {
                        found = io_bsd_name(s, vol, key);
                    }
                    (s.io_release)(vol);
                    if found.is_some() {
                        break;
                    }
                }
                (s.io_release)(iter);
            }
            if found.is_some() {
                break;
            }
            let wait = if attempt < 25 {
                std::time::Duration::from_micros(200)
            } else {
                std::time::Duration::from_millis(1)
            };
            std::thread::sleep(wait);
        }
        (s.cf_release)(key);
        found
    }
}

/// Whether registry entry `entry` is the media named `whole_bsd` or sits
/// below it (up to 12 `IOService` parents).
#[allow(unsafe_code)]
unsafe fn io_within(s: &Di2Symbols, entry: u32, key: CPtr, whole_bsd: &str) -> bool {
    let (mut cur, mut matched) = (entry, false);
    (s.io_retain)(cur);
    for _ in 0..12 {
        if io_bsd_name(s, cur, key).as_deref() == Some(whole_bsd) {
            matched = true;
            break;
        }
        let mut parent: u32 = 0;
        if (s.io_get_parent)(cur, c"IOService".as_ptr(), &mut parent) != 0 {
            break;
        }
        (s.io_release)(cur);
        cur = parent;
    }
    (s.io_release)(cur);
    matched
}

/// BSD names of the media `whole_bsd` and every media below it (its APFS
/// container and volumes), read once from the I/O Registry.
#[allow(unsafe_code)]
pub(super) fn media_within(whole_bsd: &str) -> io::Result<Vec<String>> {
    let s = di2_symbols()?;
    let mut names = vec![whole_bsd.to_owned()];
    // SAFETY: IOKit / CoreFoundation handles are retained and released in
    // pairs; `IOServiceGetMatchingServices` consumes `matching`.
    unsafe {
        let key = (s.cf_str_create)(std::ptr::null(), c"BSD Name".as_ptr(), 0x0800_0100);
        let matching = (s.io_service_matching)(c"IOMedia".as_ptr());
        let mut iter: u32 = 0;
        let listed = !key.is_null()
            && !matching.is_null()
            && (s.io_get_matching)(0, matching, &mut iter) == 0;
        if listed {
            loop {
                let media = (s.io_iter_next)(iter);
                if media == 0 {
                    break;
                }
                if let Some(name) = io_within(s, media, key, whole_bsd)
                    .then(|| io_bsd_name(s, media, key))
                    .flatten()
                    .filter(|name| !names.contains(name))
                {
                    names.push(name);
                }
                (s.io_release)(media);
            }
            (s.io_release)(iter);
        }
        if !key.is_null() {
            (s.cf_release)(key);
        }
        if !listed {
            return Err(io::Error::other("IOKit listed no IOMedia"));
        }
    }
    Ok(names)
}

/// Whether `diskarbitrationd` still records a mounted volume path
/// (`kDADiskDescriptionVolumePathKey`) for any of the media `names`.
#[allow(unsafe_code)]
pub(super) fn da_any_mounted(names: &[String]) -> io::Result<bool> {
    let s = di2_symbols()?;
    // SAFETY: a NULL allocator is the default; every DiskArbitration object
    // created here is released once before returning.
    unsafe {
        let session = (s.da_session)(std::ptr::null());
        if session.is_null() {
            return Err(io::Error::other("DASessionCreate failed"));
        }
        let mut mounted = false;
        for name in names {
            let Ok(c_name) = CString::new(name.as_str()) else {
                continue;
            };
            let disk = (s.da_disk)(std::ptr::null(), session, c_name.as_ptr());
            if disk.is_null() {
                continue;
            }
            let desc = (s.da_describe)(disk);
            if !desc.is_null() {
                mounted |= (s.cf_dict_has)(desc, s.da_volume_path) != 0;
                (s.cf_release)(desc);
            }
            (s.cf_release)(disk);
            if mounted {
                break;
            }
        }
        (s.cf_release)(session);
        Ok(mounted)
    }
}

#[allow(unsafe_code)]
unsafe fn io_bsd_name(s: &Di2Symbols, entry: u32, key: CPtr) -> Option<String> {
    let prop = (s.io_create_prop)(entry, key, std::ptr::null(), 0);
    if prop.is_null() {
        return None;
    }
    let mut buf = [0u8; 64];
    let ok = (s.cf_str_get)(
        prop,
        buf.as_mut_ptr().cast(),
        buf.len() as isize,
        0x0800_0100,
    );
    (s.cf_release)(prop);
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end]).ok().map(str::to_owned)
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
