//! macOS process facts and low-level Darwin filesystem/DiskImages2 syscalls.
//! Each fact is read once; nothing is retried. The mount table and a forced
//! unmount stay with the Sandbox driver (layerfs-project#112 split them from
//! this file).
pub use super::darwin_parse::{
    set_mtime_fd, set_mtime_nofollow, BulkEntry, BulkEntryKind, BulkEntryRef, SearchHit,
    SearchOutcome, VolModStamp,
};
use super::{
    darwin_parse::{
        c_char_lossy, cpath, from_info, invalid, pack_search_ts, parse_boottime,
        parse_search_records, parse_vol_stamp, uuid, visit_bulk_records, AttrList,
        ATTR_CMN_ACCESSMASK, ATTR_CMN_CHGTIME, ATTR_CMN_FILEID, ATTR_CMN_MODTIME, ATTR_CMN_NAME,
        ATTR_CMN_OBJTYPE, ATTR_CMN_PARENTID, ATTR_CMN_RETURNED_ATTRS, ATTR_FILE_DATALENGTH,
        ATTR_VOL_DIRCOUNT, ATTR_VOL_FILECOUNT, ATTR_VOL_INFO,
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
        atomic::{AtomicI32, AtomicU64, Ordering},
        Mutex, OnceLock,
    },
};

/// Wait for volume writeback completion (`SYNC_VOLUME_WAIT = 0x02` in macOS
/// SDK `<unistd.h>`).
const SYNC_VOLUME_WAIT: libc::c_int = 0x02;
const FSOPT_NOFOLLOW: u64 = 0x1;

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

fn boottime() -> io::Result<u128> {
    let mut raw = [0u8; std::mem::size_of::<libc::timeval>()];
    let n = sysctl("kern.boottime", &mut raw)?;
    parse_boottime(&raw[..n])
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

/// Reads every entry of `dir` along with its `stat` attributes in batched
/// `getattrlistbulk(2)` calls, avoiding per-entry `lstat(2)` syscalls.
pub fn read_dir_bulk(dir: &Path) -> io::Result<Vec<BulkEntry>> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut entries = Vec::new();
    read_dir_bulk_into(dir, &mut buf, &mut entries)?;
    Ok(entries)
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

/// Reads every entry of an already-open directory descriptor via `getattrlistbulk(2)`.
pub fn read_dir_bulk_fd(
    fd: RawFd,
    buf: &mut Vec<u8>,
    entries: &mut Vec<BulkEntry>,
) -> io::Result<()> {
    entries.clear();
    let _ = visit_dir_bulk_fd::<std::convert::Infallible>(fd, buf, |e| {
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
    let fd = open_dir_fd(dir)?;
    read_dir_bulk_fd(fd.as_raw_fd(), buf, entries)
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

/// Searches the APFS catalog of `mount_point` via `searchfs(2)` for every file
/// or directory whose `st_ctime >= (since_sec, since_nsec)`.
#[allow(unsafe_code)]
pub fn search_changed_since(
    mount_point: &Path,
    since_sec: i64,
    since_nsec: u32,
    max_matches: usize,
) -> io::Result<SearchOutcome> {
    const SRCHFS_START: libc::c_ulong = 0x1;
    const SRCHFS_MATCHDIRS: libc::c_ulong = 0x4;
    const SRCHFS_MATCHFILES: libc::c_ulong = 0x8;
    #[repr(C)]
    struct FsSearchBlock {
        returnattrs: *mut AttrList,
        returnbuffer: *mut libc::c_void,
        returnbuffersize: libc::size_t,
        maxmatches: libc::c_ulong,
        timelimit: libc::timeval,
        searchparams1: *mut libc::c_void,
        sizeofsearchparams1: libc::size_t,
        searchparams2: *mut libc::c_void,
        sizeofsearchparams2: libc::size_t,
        searchattrs: AttrList,
    }
    #[repr(C)]
    struct SearchState {
        reserved: [u8; 556],
    }
    extern "C" {
        fn searchfs(
            path: *const libc::c_char,
            searchblock: *mut FsSearchBlock,
            nummatches: *mut libc::c_ulong,
            scriptcode: u32,
            options: libc::c_ulong,
            state: *mut SearchState,
        ) -> libc::c_int;
    }

    let c_path = cpath(mount_point)?;
    let mut ret_attrs = AttrList::new(
        ATTR_CMN_NAME | ATTR_CMN_OBJTYPE | ATTR_CMN_FILEID | ATTR_CMN_PARENTID,
        0,
        0,
    );
    let mut p1 = pack_search_ts(since_sec, since_nsec as i64);
    let mut p2 = pack_search_ts(since_sec.saturating_add(86_400 * 365 * 50), 999_999_999);
    let mut buf = vec![0u8; 256 * 1024];
    let mut sb = FsSearchBlock {
        returnattrs: &mut ret_attrs,
        returnbuffer: buf.as_mut_ptr().cast(),
        returnbuffersize: buf.len(),
        maxmatches: (max_matches.min(2048) + 1) as libc::c_ulong,
        timelimit: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        searchparams1: p1.as_mut_ptr().cast(),
        sizeofsearchparams1: p1.len(),
        searchparams2: p2.as_mut_ptr().cast(),
        sizeofsearchparams2: p2.len(),
        searchattrs: AttrList::new(ATTR_CMN_CHGTIME, 0, 0),
    };
    let mut state = SearchState {
        reserved: [0u8; 556],
    };
    let mut opts = SRCHFS_START | SRCHFS_MATCHFILES | SRCHFS_MATCHDIRS;
    let mut hits = Vec::new();
    loop {
        let mut matches: libc::c_ulong = 0;
        // SAFETY: all pointers in `sb`, `c_path`, `matches`, and `state` are valid
        // for the duration of `searchfs(2)`.
        let rc = unsafe { searchfs(c_path.as_ptr(), &mut sb, &mut matches, 0, opts, &mut state) };
        let err = if rc == 0 {
            0
        } else {
            io::Error::last_os_error().raw_os_error().unwrap_or(0)
        };
        opts &= !SRCHFS_START;
        if rc != 0 && err != libc::EAGAIN {
            return Err(io::Error::from_raw_os_error(err));
        }
        if parse_search_records(&buf, matches as usize, max_matches, &mut hits)? {
            return Ok(SearchOutcome::Overflow);
        }
        if rc == 0 {
            return Ok(SearchOutcome::Hits(hits));
        }
    }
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
}

// SAFETY: loaded dynamic library symbols are immutable process-wide addresses.
#[allow(unsafe_code)]
unsafe impl Send for Di2Symbols {}
#[allow(unsafe_code)]
unsafe impl Sync for Di2Symbols {}

#[allow(unsafe_code, clippy::missing_transmute_annotations)]
fn di2_symbols() -> io::Result<&'static Di2Symbols> {
    static SYMS: OnceLock<Result<Di2Symbols, String>> = OnceLock::new();
    SYMS.get_or_init(|| unsafe {
        let open_lib = |p: &str| -> Result<Ptr, String> {
            let c = CString::new(p).map_err(|_| p.to_owned())?;
            let h = libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL);
            (!h.is_null())
                .then_some(h)
                .ok_or_else(|| format!("dlopen {p}"))
        };
        let sym = |h: Ptr, n: &str| -> Result<Ptr, String> {
            let c = CString::new(n).map_err(|_| n.to_owned())?;
            let p = libc::dlsym(h, c.as_ptr());
            (!p.is_null())
                .then_some(p)
                .ok_or_else(|| format!("dlsym {n}"))
        };
        let objc = open_lib("/usr/lib/libobjc.A.dylib")?;
        let _ = open_lib("/System/Library/Frameworks/Foundation.framework/Foundation")?;
        let cf = open_lib("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")?;
        let iok = open_lib("/System/Library/Frameworks/IOKit.framework/IOKit")?;
        let _ = open_lib("/System/Library/PrivateFrameworks/DiskImages2.framework/DiskImages2")?;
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
            if target.starts_with("http://") || target.starts_with("https://") {
                mb(params, sel(b"setOnDiskCache:\0"), 0);
                mu64(params, sel(b"setBlockSize:\0"), 4096);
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
            let _ = eject_disk(&whole_dev);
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
                    let (mut cur, mut matched) = (vol, false);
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
                    if matched {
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

type TermHook = (u64, Box<dyn FnOnce() + Send + 'static>);
static TERM_PIPE_WR: AtomicI32 = AtomicI32::new(-1);
static TERM_NEXT_ID: AtomicU64 = AtomicU64::new(1);
static TERM_HOOKS: OnceLock<Mutex<Vec<TermHook>>> = OnceLock::new();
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
fn ensure_term_handler() {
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
                if let Some(hooks) = TERM_HOOKS.get() {
                    let list: Vec<TermHook> =
                        std::mem::take(&mut *hooks.lock().unwrap_or_else(|e| e.into_inner()));
                    for (_, cb) in list {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cb));
                    }
                }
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

/// Registers a process-termination cleanup hook (run on `SIGTERM` before
/// re-raising `SIGTERM` with `SIG_DFL`) and returns its handle id.
pub fn register_term_cleanup(cb: Box<dyn FnOnce() + Send + 'static>) -> u64 {
    let id = TERM_NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let hooks = TERM_HOOKS.get_or_init(|| Mutex::new(Vec::new()));
    hooks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((id, cb));
    ensure_term_handler();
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
