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

fn sysctl_uint(name: &str) -> Option<u64> {
    let mut buffer = [0u8; 8];
    let len = sysctl(name, &mut buffer).ok()?;
    match len {
        8 => Some(u64::from_ne_bytes(buffer)),
        4 => Some(u64::from(u32::from_ne_bytes([
            buffer[0], buffer[1], buffer[2], buffer[3],
        ]))),
        _ => None,
    }
}

fn sysctl_i32(name: &str) -> Option<i32> {
    let mut buffer = [0u8; 4];
    let len = sysctl(name, &mut buffer).ok()?;
    (len == 4).then(|| i32::from_ne_bytes(buffer))
}

/// Samples macOS physical RAM, reclaimable/free page budget, and VM pressure.
pub(super) fn host_memory_info() -> Option<super::memory::MemoryInfo> {
    let total_bytes = sysctl_uint("hw.memsize")?;
    let page_size = sysctl_uint("vm.pagesize").filter(|&p| p > 0)?;
    let free = sysctl_uint("vm.page_free_count").unwrap_or(0);
    let external = sysctl_uint("vm.page_pageable_external_count").unwrap_or(0);
    let purgeable = sysctl_uint("vm.page_purgeable_count").unwrap_or(0);
    let available_bytes = free
        .saturating_add(external)
        .saturating_add(purgeable)
        .saturating_mul(page_size)
        .min(total_bytes);
    let level = sysctl_i32("kern.memorystatus_vm_pressure_level").unwrap_or(1);
    let pressure = super::memory::pressure_from_darwin_level(level);
    Some(super::memory::MemoryInfo {
        total_bytes,
        available_bytes,
        pressure,
    })
}

const PRESSURE_MASK: usize = 0x01 | 0x02 | 0x04;
const DISPATCH_QUEUE_PRIORITY_DEFAULT: libc::c_long = 0;

#[repr(C)]
struct DispatchSourceTypeS {
    _opaque: [u8; 0],
}

extern "C" {
    static _dispatch_source_type_memorypressure: DispatchSourceTypeS;
    fn dispatch_get_global_queue(
        identifier: libc::c_long,
        flags: libc::uintptr_t,
    ) -> *mut libc::c_void;
    fn dispatch_source_create(
        source_type: *const DispatchSourceTypeS,
        handle: libc::uintptr_t,
        mask: libc::uintptr_t,
        queue: *mut libc::c_void,
    ) -> *mut libc::c_void;
    fn dispatch_set_context(object: *mut libc::c_void, context: *mut libc::c_void);
    fn dispatch_source_set_event_handler_f(
        source: *mut libc::c_void,
        handler: extern "C" fn(*mut libc::c_void),
    );
    fn dispatch_source_set_cancel_handler_f(
        source: *mut libc::c_void,
        handler: extern "C" fn(*mut libc::c_void),
    );
    fn dispatch_source_get_data(source: *mut libc::c_void) -> libc::uintptr_t;
    fn dispatch_source_cancel(source: *mut libc::c_void);
    fn dispatch_resume(object: *mut libc::c_void);
    fn dispatch_release(object: *mut libc::c_void);
}

struct PressureContext {
    source: *mut libc::c_void,
    signal: std::sync::Arc<super::memory::PressureSignal>,
}

#[allow(unsafe_code)]
extern "C" fn on_memory_pressure(raw: *mut libc::c_void) {
    // SAFETY: `raw` points to a heap-allocated `PressureContext` installed by
    // `DarwinPressureSource::new` and freed only in `on_memory_pressure_cancel`
    // strictly after libdispatch has drained all event handlers.
    let ctx = unsafe { &*(raw as *const PressureContext) };
    // SAFETY: `ctx.source` is the active libdispatch memorypressure source
    // invoking this handler.
    let bits = unsafe { dispatch_source_get_data(ctx.source) };
    let pressure = super::memory::pressure_from_darwin_level(bits as i32);
    ctx.signal.notify_pressure(pressure);
}

#[allow(unsafe_code)]
extern "C" fn on_memory_pressure_cancel(raw: *mut libc::c_void) {
    // SAFETY: `raw` was produced by `Box::into_raw` in
    // `DarwinPressureSource::new`; libdispatch runs this cancel handler at
    // most once after all event handlers complete.
    drop(unsafe { Box::from_raw(raw as *mut PressureContext) });
}

/// macOS `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE` subscription forwarding kernel
/// pressure transitions to a `PressureSignal`.
pub(super) struct DarwinPressureSource {
    source: *mut libc::c_void,
}

// SAFETY: libdispatch source handles are thread-safe reference-counted kernel
// objects; `DarwinPressureSource` only cancels and releases its own handle on
// Drop.
#[allow(unsafe_code)]
unsafe impl Send for DarwinPressureSource {}
// SAFETY: `DarwinPressureSource` holds an immutable thread-safe dispatch
// source handle with no interior unsynchronized mutation.
#[allow(unsafe_code)]
unsafe impl Sync for DarwinPressureSource {}

impl DarwinPressureSource {
    #[allow(unsafe_code)]
    pub(super) fn new(signal: std::sync::Arc<super::memory::PressureSignal>) -> io::Result<Self> {
        // SAFETY: `dispatch_get_global_queue(0, 0)` returns the process-wide
        // default concurrent queue; all C dispatch calls below check `null` on
        // `source` before configuring or resuming it.
        unsafe {
            let queue = dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_DEFAULT, 0);
            if queue.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "dispatch_get_global_queue returned null",
                ));
            }
            let source = dispatch_source_create(
                &_dispatch_source_type_memorypressure,
                0,
                PRESSURE_MASK,
                queue,
            );
            if source.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "dispatch_source_create(MEMORYPRESSURE) returned null",
                ));
            }
            let ctx = Box::into_raw(Box::new(PressureContext { source, signal }));
            dispatch_set_context(source, ctx.cast());
            dispatch_source_set_event_handler_f(source, on_memory_pressure);
            dispatch_source_set_cancel_handler_f(source, on_memory_pressure_cancel);
            dispatch_resume(source);
            Ok(Self { source })
        }
    }
}

impl Drop for DarwinPressureSource {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: `self.source` is an active retained dispatch source created in
        // `Self::new`; cancelling triggers `on_memory_pressure_cancel` to free
        // `PressureContext`, and `dispatch_release` balances our retain.
        unsafe {
            dispatch_source_cancel(self.source);
            dispatch_release(self.source);
        }
    }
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
