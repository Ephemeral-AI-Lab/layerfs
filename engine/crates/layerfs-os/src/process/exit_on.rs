//! A signal that ends the process with a code of the caller's choosing
//! (layerfs-cli `signals.rs`, layerfs-project#373 review 7): once the
//! command's own wait for `SIGINT` and `SIGTERM` failed, a handler gives
//! them the codes a working wait gives, instead of their default action,
//! which a shell shows as `128 + signal` (130 for `SIGINT`, the code of a
//! clean `Stopped`). This crate's third audited `unsafe` file: `sigaction`,
//! and the handler's `_exit`.
use nix::libc;
use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};

/// The code [`exit_on`] ends the process with.
static CODE: AtomicI32 = AtomicI32::new(0);
/// The flag that, once set, makes a signal change nothing.
static UNLESS: AtomicPtr<AtomicBool> = AtomicPtr::new(std::ptr::null_mut());

/// Gives `signal` a handler that ends the process at once with `code`
/// while `unless` is false, and does nothing once it is true (the
/// command's answer is written in full). `_exit` ends it: no destructor,
/// flush or other handler runs. Every call shares one `code` and one
/// `unless`, the last given. The signal's own block mask is the caller's:
/// a thread that blocks it never takes it, and one that does not sees its
/// interrupted system calls restarted (`SA_RESTART`) once the handler
/// returns.
#[allow(unsafe_code)]
pub fn exit_on(signal: Signal, code: u8, unless: &'static AtomicBool) -> nix::Result<()> {
    CODE.store(i32::from(code), Ordering::SeqCst);
    UNLESS.store(std::ptr::from_ref(unless).cast_mut(), Ordering::SeqCst);
    let action = SigAction::new(
        SigHandler::Handler(taken),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    // SAFETY: `taken` does only async-signal-safe work: atomic loads and
    // `_exit`.
    unsafe { sigaction(signal, &action) }.map(|_| ())
}

/// The handler [`exit_on`] sets.
#[allow(unsafe_code)]
extern "C" fn taken(_signal: libc::c_int) {
    let unless = UNLESS.load(Ordering::SeqCst);
    // SAFETY: `unless` is null or was made from a `&'static AtomicBool`.
    if !unless.is_null() && unsafe { &*unless }.load(Ordering::SeqCst) {
        return;
    }
    // SAFETY: `_exit` is async-signal-safe; it ends the process at once.
    unsafe { libc::_exit(CODE.load(Ordering::SeqCst)) }
}
