//! Holds one FUSE reply between the daemon and the kernel.
//!
//! The daemon has done and recorded what a request asked before it writes the
//! reply, and the kernel shows it only once it has read that reply. This gate
//! stops the write itself. The test binary has its own `read` and `writev`,
//! which the static linker binds in place of the C library's: `read` notes the
//! request the test named when the daemon takes it, and `writev` waits on that
//! request's reply. Both pass every call on. While the reply is held the
//! daemon knows the change and the kernel does not, however fast either is.
//!
//! One hold at a time in a process. Include as
//! `#[path = "../support/gate/reply.rs"] mod reply_gate;`.
use nix::libc::{c_int, c_void, dlsym, iovec, size_t, ssize_t, RTLD_NEXT};
use std::{
    ffi::CStr,
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// The operation codes of `fuse_in_header`.
pub const RENAME: u32 = 12;
pub const WRITE: u32 = 16;
pub const CREATE: u32 = 35;
/// No gate waits longer: a test that lost its release fails, it never hangs.
const LIMIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq)]
enum State {
    Open,
    /// Waits for the next request with this operation code.
    Armed(u32),
    /// Holds the reply to this request.
    Asked(u64),
    Held,
}
static STATE: Mutex<State> = Mutex::new(State::Open);
static CHANGED: Condvar = Condvar::new();

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The hold; dropping it lets the reply go.
pub struct Hold(());

/// Holds the reply to the next request whose operation code is `operation`.
pub fn hold_next(operation: u32) -> Hold {
    let mut state = state();
    assert!(*state == State::Open, "one held reply at a time");
    *state = State::Armed(operation);
    Hold(())
}
impl Hold {
    /// Whether the reply is held now, waited for within the bound.
    pub fn held(&self) -> bool {
        let waited = CHANGED.wait_timeout_while(state(), LIMIT, |state| *state != State::Held);
        *waited.unwrap_or_else(PoisonError::into_inner).0 == State::Held
    }
}
impl Drop for Hold {
    fn drop(&mut self) {
        *state() = State::Open;
        CHANGED.notify_all();
    }
}

fn word(header: &[u8; 16], at: usize) -> u32 {
    u32::from_ne_bytes(header[at..at + 4].try_into().expect("four bytes"))
}
fn request(header: &[u8; 16]) -> u64 {
    u64::from_ne_bytes(header[8..].try_into().expect("eight bytes"))
}
/// `fuse_in_header`: length, operation, request.
fn taken(header: &[u8; 16], total: usize) {
    let mut state = state();
    if *state == State::Armed(word(header, 4)) && word(header, 0) as usize == total {
        *state = State::Asked(request(header));
    }
}
/// `fuse_out_header`: length, error, request.
fn answered(header: &[u8; 16], total: usize) {
    let mut state = state();
    if *state == State::Asked(request(header)) && word(header, 0) as usize == total {
        *state = State::Held;
        CHANGED.notify_all();
        let _ = CHANGED.wait_timeout_while(state, LIMIT, |state| *state == State::Held);
    }
}
/// The C library's own function `name`.
fn library(name: &CStr) -> *mut c_void {
    // SAFETY: a NUL-terminated name; the next definition of a symbol this
    // binary defines is the C library's.
    let function = unsafe { dlsym(RTLD_NEXT, name.as_ptr()) };
    assert!(!function.is_null(), "the C library's {name:?}");
    function
}

/// The C library's `read`, then the gate.
#[no_mangle]
unsafe extern "C" fn read(fd: c_int, buffer: *mut c_void, count: size_t) -> ssize_t {
    type Read = unsafe extern "C" fn(c_int, *mut c_void, size_t) -> ssize_t;
    // SAFETY: the C library's `read` has this signature and gets the caller's
    // arguments; it filled the bytes it counted.
    unsafe {
        let done = std::mem::transmute::<*mut c_void, Read>(library(c"read"))(fd, buffer, count);
        if done >= 16 {
            taken(&buffer.cast::<[u8; 16]>().read_unaligned(), done as usize);
        }
        done
    }
}
/// The gate, then the C library's `writev`.
#[no_mangle]
unsafe extern "C" fn writev(fd: c_int, parts: *const iovec, count: c_int) -> ssize_t {
    type Writev = unsafe extern "C" fn(c_int, *const iovec, c_int) -> ssize_t;
    // SAFETY: the caller passes `count` readable parts, as `writev` requires;
    // the C library's has this signature and gets the caller's arguments.
    unsafe {
        if count > 0 {
            let parts = std::slice::from_raw_parts(parts, count as usize);
            if parts[0].iov_len >= 16 {
                let header = parts[0].iov_base.cast::<[u8; 16]>().read_unaligned();
                answered(&header, parts.iter().map(|part| part.iov_len).sum());
            }
        }
        std::mem::transmute::<*mut c_void, Writev>(library(c"writev"))(fd, parts, count)
    }
}
