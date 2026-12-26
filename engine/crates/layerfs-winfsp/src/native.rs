//! The C shim owns SDK layouts and one descriptor context per Open.
use crate::{kernel::Kernel, Node, Status, INVALID, IO, UNSUPPORTED};
use layerfs_overlay::KernelMount;
use layerfs_vfs::ports::mount::MountServices;
use std::{
    ffi::c_void,
    ptr, slice,
    sync::{atomic::Ordering::Relaxed, Arc},
};

#[repr(C)]
struct Call {
    node: Node,
    path: *const u16,
    other: *const u16,
    buffer: *mut u8,
    offset: u64,
    length: u32,
    transferred: u32,
    flags: u32,
    normalized: *mut u16,
    capacity: u32,
    used: u32,
}
// Windows x64 ABI shared only with native.c. Pin both sides independently.
const _: () = {
    use std::mem::{align_of, offset_of, size_of};
    assert!(size_of::<Node>() == 56 && align_of::<Node>() == 8);
    assert!(offset_of!(Node, serial) == 0);
    assert!(offset_of!(Node, handle) == 8);
    assert!(offset_of!(Node, size) == 16);
    assert!(offset_of!(Node, time) == 24);
    assert!(offset_of!(Node, directory) == 32);
    assert!(offset_of!(Node, mode) == 36);
    assert!(offset_of!(Node, reparse) == 40);
    assert!(offset_of!(Node, aliases) == 44);
    assert!(offset_of!(Node, attributes) == 48);
    assert!(size_of::<Call>() == 120 && align_of::<Call>() == 8);
    assert!(offset_of!(Call, node) == 0);
    assert!(offset_of!(Call, path) == 56);
    assert!(offset_of!(Call, other) == 64);
    assert!(offset_of!(Call, buffer) == 72);
    assert!(offset_of!(Call, offset) == 80);
    assert!(offset_of!(Call, length) == 88);
    assert!(offset_of!(Call, transferred) == 92);
    assert!(offset_of!(Call, flags) == 96);
    assert!(offset_of!(Call, normalized) == 104);
    assert!(offset_of!(Call, capacity) == 112);
    assert!(offset_of!(Call, used) == 116);
};

extern "C" {
    fn lfs_probe(version: *mut u32) -> Status;
    fn lfs_pause(fs: *mut c_void) -> u8;
    fn lfs_busy(
        fs: *mut c_void,
        handles: *mut u64,
        writers: *mut u64,
        opener: *mut u32,
        inode: *mut u64,
    );
    fn lfs_resume(fs: *mut c_void);
    fn lfs_authorize(text: *const u16, directory: u8) -> u8;
    fn lfs_compare(a: *const u16, alen: i32, b: *const u16, blen: i32) -> i32;
    fn lfs_start(
        kernel: *const c_void,
        path: *mut u16,
        backing: *const u16,
        fold: u8,
        network: u8,
        fs: *mut *mut c_void,
    ) -> Status;
    fn lfs_stop(fs: *mut c_void);
    fn lfs_append(c: *mut Call, node: *const Node, name: *const u16, len: u32) -> u8;
}

/// Holds the stable address seen by WinFsp until its dispatcher has joined.
pub struct Drive {
    fs: *mut c_void,
    kernel: Box<Kernel>,
    _point: Vec<u16>,
    _backing: Vec<u16>,
}

pub(crate) fn authorize(bytes: &[u8], directory: bool) -> Result<(), Status> {
    if bytes.len() % 2 != 0 {
        return Err(IO);
    }
    let mut text: Vec<_> = bytes
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    if text.contains(&0) {
        return Err(IO);
    }
    text.push(0);
    // SAFETY: NUL-terminated Windows SDDL valid for this synchronous check.
    if unsafe { lfs_authorize(text.as_ptr(), u8::from(directory)) } == 0 {
        return Err(0xc0000022);
    }
    Ok(())
}

pub(crate) fn same_name(a: &str, b: &str) -> Result<bool, Status> {
    if a.is_ascii() && b.is_ascii() {
        return Ok(a.eq_ignore_ascii_case(b));
    }
    let a: Vec<_> = a.encode_utf16().collect();
    let b: Vec<_> = b.encode_utf16().collect();
    // SAFETY: both slices are valid for the supplied UTF-16 code unit counts.
    match unsafe { lfs_compare(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32) } {
        0 => Err(IO),
        2 => Ok(true),
        _ => Ok(false),
    }
}
impl Drive {
    pub fn version() -> Result<String, String> {
        static VERSION: std::sync::OnceLock<Result<String, String>> = std::sync::OnceLock::new();
        VERSION
            .get_or_init(|| {
                let mut version = 0;
                // SAFETY: initialized output and a process-lifetime SDK module.
                let status = unsafe { lfs_probe(&mut version) };
                if status != 0 {
                    return Err(format!(
                        "WinFsp x64 unavailable ({status:#010x}), install WinFsp 2.2"
                    ));
                }
                if version < 0x20002 {
                    return Err("Unsupported: install WinFsp 2.2 or later".into());
                }
                Ok(format!("{}.{}", version >> 16, version & 0xffff))
            })
            .clone()
    }

    /// Hold the same coarse operation guard as the WinFsp dispatcher.
    pub fn idle<T, E: From<String>>(&self, action: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        self.with_idle(|message| Err(message.into()), action)
    }

    /// An idle timer may skip a busy observation. A fence or any error
    /// from the action still stops the timer.
    pub fn if_idle<E: From<String>>(
        &self,
        action: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        self.with_idle(|_| Ok(()), action)
    }

    fn with_idle<T, E: From<String>>(
        &self,
        busy: impl FnOnce(String) -> Result<T, E>,
        action: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        struct Guard(*mut c_void);
        impl Drop for Guard {
            fn drop(&mut self) {
                // SAFETY: paired on the same thread before the drive can stop.
                unsafe { lfs_resume(self.0) }
            }
        }
        // SAFETY: self borrows a live dispatcher across this guard.
        if unsafe { lfs_pause(self.fs) } == 0 {
            return busy(String::from("filesystem busy"));
        }
        let _guard = Guard(self.fs);
        let (mut handles, mut writers, mut opener, mut inode) = (0, 0, 0, 0);
        // SAFETY: guard above serializes descriptor inspection and cleanup.
        unsafe { lfs_busy(self.fs, &mut handles, &mut writers, &mut opener, &mut inode) }
        if self.kernel.fence.stopped() {
            return Err(String::from("filesystem fenced").into());
        }
        if handles != 0 || writers != 0 {
            return busy(format!("filesystem busy: handles={handles} writers={writers} sample_open_pid={opener} inode={inode}"));
        }
        self.kernel.clear_names();
        action()
    }
    pub fn seal(&self) {
        self.kernel.closing.store(true, Relaxed)
    }

    pub fn start(
        letter: char,
        services: Arc<dyn MountServices>,
        mount: KernelMount,
        root: u64,
    ) -> Result<Self, String> {
        if !letter.is_ascii_uppercase() {
            return Err("expected an uppercase drive letter".into());
        }
        Self::start_at(
            &format!("{letter}:"),
            &std::env::temp_dir(),
            services,
            mount,
            root,
            false,
            false,
        )
    }
    pub fn start_at(
        path: &str,
        backing: &std::path::Path,
        services: Arc<dyn MountServices>,
        mount: KernelMount,
        root: u64,
        fold: bool,
        network: bool,
    ) -> Result<Self, String> {
        use std::os::windows::ffi::OsStrExt;
        Self::version()?;
        let mut point: Vec<u16> = path.encode_utf16().collect();
        let mut backing: Vec<u16> = backing.as_os_str().encode_wide().collect();
        if point.contains(&0) || backing.contains(&0) {
            return Err("invalid path".into());
        }
        point.push(0);
        backing.push(0);
        let kernel = Box::new(Kernel::new(services, mount, root, fold));
        let mut fs = ptr::null_mut();
        // SAFETY: the box outlives the dispatcher, even on start failure.
        let status = unsafe {
            lfs_start(
                ptr::from_ref(&*kernel).cast(),
                point.as_mut_ptr(),
                backing.as_ptr(),
                u8::from(fold),
                u8::from(network),
                &mut fs,
            )
        };
        if status != 0 {
            return Err(format!("WinFsp start: NTSTATUS {status:#010x}"));
        }
        Ok(Self {
            fs,
            kernel,
            _point: point,
            _backing: backing,
        })
    }

    pub fn link(&self, source: &str, destination: &str, symbolic: bool) -> Result<String, String> {
        self.idle(|| {
            if !symbolic {
                self.check()?
            }
            let result = self.kernel.add_link(source, destination, symbolic);
            if result.is_err() {
                self.kernel.replied();
            }
            if self.kernel.fence.stopped() {
                return Err("link outcome unknown, filesystem fenced".into());
            }
            result
                .map(|id| format!("linked {destination} id={id}"))
                .map_err(|s| format!("link refused: NTSTATUS {s:#010x}"))
        })
    }
    pub fn outstanding(&self) -> u64 {
        self.kernel.opens.load(Relaxed)
    }
    pub fn force(mut self) {
        self.seal();
        self.detach();
        self.kernel.fence.stop();
    }
    pub fn check(&self) -> Result<(), String> {
        if self.kernel.fence.stopped() {
            return Err("filesystem fenced".into());
        }
        if self.kernel.opens.load(Relaxed) != 0 {
            return Err("close all Windows handles before Commit".into());
        }
        Ok(())
    }

    fn detach(&mut self) {
        if !self.fs.is_null() {
            // SAFETY: called once on the owning thread, joins all callbacks.
            unsafe { lfs_stop(std::mem::replace(&mut self.fs, ptr::null_mut())) }
        }
    }

    pub fn stop(mut self) -> Result<(), String> {
        self.detach();
        if self.kernel.fence.stopped() {
            return Err("filesystem fenced during teardown".into());
        }
        let opens = self.kernel.opens.load(Relaxed);
        let lookups = self.kernel.lookups.load(Relaxed);
        if opens != 0 || lookups != 0 {
            return Err(format!("remaining opens={opens} lookups={lookups}"));
        }
        self.kernel.fence.stop();
        Ok(())
    }
}
impl Drop for Drive {
    fn drop(&mut self) {
        self.detach()
    }
}

// SAFETY: called only by native.c with WinFsp's NUL-terminated UTF-16 names.
unsafe fn path(p: *const u16) -> Result<String, Status> {
    if p.is_null() {
        return Err(INVALID);
    }
    let mut len = 0;
    // SAFETY: the caller supplies a terminated WCHAR string through this scan.
    while unsafe { *p.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the scan established the initialized prefix of this live string.
    String::from_utf16(unsafe { slice::from_raw_parts(p, len) }).map_err(|_| INVALID)
}

// SAFETY: the SDK owns all pointed-to storage for this synchronous callback.
// native.c supplies byte counts for data and SDDL, UTF-16 units for the
// reparse target and byte capacity for normalized names. The latter two
// use aligned WCHAR arrays. ReadDirectory returns its buffer to the SDK
// without a concurrent Rust borrow. No slice escapes this call.
unsafe fn dispatch(k: &Kernel, op: u32, c: &mut Call) -> Result<(), Status> {
    if (k.fence.stopped() || k.closing.load(Relaxed)) && !matches!(op, 4 | 11) {
        return Err(IO);
    }
    if c.length != 0 && c.buffer.is_null() && matches!(op, 3 | 6 | 7 | 10 | 18..=20) {
        return Err(INVALID);
    }
    let node = c.node;
    if node.reparse != 0 && matches!(op, 6..=8 | 10 | 14 | 22) {
        return Err(UNSUPPORTED);
    }
    let resolved = if !c.path.is_null() && op != 10 {
        // SAFETY: the path, if present, is a terminated SDK name.
        let exact = unsafe { path(c.path) }
            .and_then(|path| k.normalize(path))
            .map_err(|e| if op == 13 { k.fail(e) } else { e })?;
        if !c.normalized.is_null() {
            let units: Vec<u16> = exact.encode_utf16().collect();
            if units.len() * 2 > c.capacity as usize {
                return Err(INVALID);
            }
            // SAFETY: separate UTF-16 output, capacity checked in bytes above.
            unsafe { ptr::copy_nonoverlapping(units.as_ptr(), c.normalized, units.len()) };
            c.used = (units.len() * 2) as u32;
        }
        Some(exact)
    } else {
        None
    };
    let name = || resolved.as_deref().ok_or(INVALID);
    match op {
        1 => c.node = k.by_name(name()?)?,
        2 => c.node = k.open(name()?, c.flags & 2 != 0)?,
        3 => {
            c.node = k.create(
                name()?,
                c.flags & 1 != 0,
                c.flags & 2 != 0,
                node.attributes,
                (c.length != 0)
                    // SAFETY: the C shim owns this nonempty SDDL for create.
                    .then(|| {
                        unsafe { slice::from_raw_parts(c.buffer, c.length as usize) }.to_vec()
                    }),
            )?
        }
        4 => k.close(node)?,
        5 => c.node = k.stat(node)?,
        6 if c.length != 0 => {
            // SAFETY: exclusive SDK read output for this nonempty byte range.
            let out = unsafe { slice::from_raw_parts_mut(c.buffer.cast(), c.length as usize) };
            c.transferred = k.read(node, c.offset, out)?;
        }
        7 if c.length != 0 => {
            // SAFETY: immutable SDK write input, borrowed only for this request.
            let data = unsafe { slice::from_raw_parts(c.buffer, c.length as usize) };
            let attributes = k.flags(node)?;
            (c.node, c.transferred) = k.write(node, c.offset, c.flags, data)?;
            c.node.attributes = attributes;
        }
        6 | 7 => c.node = k.stat(node)?,
        8 => {
            let attributes = k.flags(node)?;
            c.node = k.resize(node, c.offset, c.flags != 0)?;
            c.node.attributes = attributes;
        }
        9 => {
            let old = name()?;
            // SAFETY: rename passes the terminated destination as other.
            let new = k.rename_target(old, unsafe { path(c.other) }?)?;
            k.rename(node, old, &new, c.flags != 0)?;
        }
        10 => {
            let marker = if c.path.is_null() {
                None
            } else {
                // SAFETY: non-null enumeration markers are terminated strings.
                Some(unsafe { path(c.path) }?)
            };
            let mut error = None;
            let end = k.list(node, marker, |mut entry, name| {
                entry.attributes = match k.flags(entry) {
                    Ok(bits) => bits,
                    Err(status) => {
                        error = Some(status);
                        return false;
                    }
                };
                let units: Vec<_> = name.encode_utf16().collect();
                // SAFETY: the shim copies these UTF-16 units before returning.
                unsafe { lfs_append(c, &entry, units.as_ptr(), units.len() as u32) != 0 }
            })?;
            if let Some(status) = error {
                return Err(status);
            }
            if end {
                // SAFETY: a null entry with no name is the SDK end marker.
                unsafe { lfs_append(c, ptr::null(), ptr::null(), 0) };
            }
        }
        11 => k.replied(),
        12 => k.remove(node, name()?, false)?,
        // Cleanup cannot return failure to the kernel. Fence on divergence.
        13 => name()
            .and_then(|p| k.remove(node, p, true))
            .map_err(|e| k.fail(e))?,
        14 => c.node = k.basic(node, c.flags, c.offset)?,
        15 => {
            let target = if c.path.is_null() {
                k.target(node)?
            } else {
                k.named_target(name()?)?
            };
            if !c.buffer.is_null() {
                let units: Vec<u16> = target
                    .trim_end_matches('/')
                    .replace('/', "\\")
                    .encode_utf16()
                    .collect();
                if units.len() > c.length as usize {
                    return Err(INVALID);
                }
                // SAFETY: reparse_data supplies an aligned, separate WCHAR array.
                unsafe { ptr::copy_nonoverlapping(units.as_ptr(), c.buffer.cast(), units.len()) };
                c.transferred = units.len() as u32;
            }
        }
        16 => {
            // SAFETY: create passes a terminated copy of the reparse target.
            c.node = k.symlink(name()?, &unsafe { path(c.other) }?, c.flags & 1 != 0)?;
            k.opens.fetch_add(1, Relaxed);
        }
        // SAFETY: conversion supplies the same terminated target as create.
        17 => c.node = k.convert(node, name()?, &unsafe { path(c.other) }?)?,
        21 => k.archive(node).map_err(|e| k.fail(e))?,
        22 => c.node = k.overwrite(node, c.flags, c.offset != 0)?,
        18 if c.length > 0 => k.set_access(
            node,
            c.flags,
            // SAFETY: set_security owns the SDDL byte range through this copy.
            unsafe { slice::from_raw_parts(c.buffer, c.length as usize) }.to_vec(),
        )?,
        19 | 20 => {
            let descriptor = if op == 19 {
                k.acl(node)?
            } else {
                k.parent_acl(name()?)?
            };
            if let Some(bytes) = descriptor {
                if bytes.is_empty() || bytes.len() > c.length as usize || bytes.len() % 2 != 0 {
                    return Err(IO);
                }
                // SAFETY: separate load_acl output, byte count checked above.
                unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), c.buffer, bytes.len()) };
                c.transferred = bytes.len() as u32;
            }
        }
        _ => return Err(UNSUPPORTED),
    }
    Ok(())
}

// SAFETY: invoke() supplies Volume.mount (the boxed Kernel) until stop
// joins every dispatcher, and an exclusive stack Call for this callback.
#[no_mangle]
unsafe extern "C" fn lfs_call(kernel: *const c_void, op: u32, call: *mut Call) -> Status {
    if kernel.is_null() || call.is_null() {
        return INVALID;
    }
    // SAFETY: the Drive retains its boxed Kernel across all callbacks.
    let k = unsafe { &*kernel.cast::<Kernel>() };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: the exclusive Call and its SDK buffers are live for this dispatch.
        unsafe { dispatch(k, op, &mut *call) }
    })) {
        Ok(Ok(())) => 0,
        Ok(Err(status)) => {
            if !matches!(status, 0xc0000034 | 0xc0000011) {
                use std::io::Write;
                let _ = writeln!(std::io::stderr(), "op={op} status={status:#010x}");
            }
            status
        }
        Err(_) => k.fail("panic in WinFsp callback"),
    }
}
