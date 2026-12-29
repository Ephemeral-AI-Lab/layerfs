//! Linux FUSE teardown helpers: transfer a live session to forced detach,
//! report `unmount:still_mounted`, and defer blocked drain cleanup. No FUSE
//! `Retained` state exists: a mount is either gone or reported still mounted.
use super::super::{
    fuse::dispatcher::{Attached, Leaving},
    kernel::Kernel,
    receipts::KernelFailure,
    registry::bound_mut,
    Failure, Service,
};
use layerfs_fuse::mount::AbortWrite;
use layerfs_protocol::daemon::{AbortDisposition, ControlCode, MountPhase, WorkspaceToken};

/// Phase returned when a FUSE mount still appears in `/proc/self/mountinfo`
/// after detach was attempted.
pub(super) const STILL_MOUNTED: &str = "unmount:still_mounted";

pub(super) fn still_mounted_refusal(detail: String) -> Failure {
    Failure::Kernel(Box::new(KernelFailure {
        code: ControlCode::Failed,
        phase: STILL_MOUNTED,
        detail,
        evidence: None,
    }))
}

pub(super) fn abort_disposition(abort: Option<AbortWrite>) -> AbortDisposition {
    match abort {
        Some(AbortWrite::Written) => AbortDisposition::Written,
        Some(AbortWrite::Short(_)) => AbortDisposition::Short,
        Some(AbortWrite::Failed(_)) | None => AbortDisposition::Failed,
    }
}

/// Keep the same ready record and observer. A refusal restores the exact
/// owner before leaving the registry.
pub(super) fn take(kernel: &mut Kernel) -> Result<Box<Attached>, Failure> {
    let attached = match std::mem::replace(kernel, Kernel::Attaching) {
        Kernel::Ready(attached) => attached,
        other => {
            *kernel = other;
            return Err(Failure::kernel(
                ControlCode::Busy,
                "unmount:admission",
                "terminal unmount already admitted",
            ));
        }
    };
    let ready = attached.ready.clone();
    let observer = attached.session.observer();
    *kernel = Kernel::Leaving(Box::new(Leaving {
        ready,
        observer,
        phase: MountPhase::Stopping,
    }));
    Ok(attached)
}

impl Service {
    /// Keep this generation charged to the registry until its last FUSE
    /// worker exits. Reuse the one retirement closer per binding.
    pub(crate) fn defer_drain(&self, token: WorkspaceToken) -> Result<(), Failure> {
        let mut entries = self.entries.lock().map_err(|_| Failure::Poisoned)?;
        let binding = bound_mut(&mut entries, token)?;
        if binding.retirement.is_none() {
            binding.revoke();
        }
        Ok(())
    }

    pub(super) fn leaving(&self, token: WorkspaceToken, phase: MountPhase) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Ok(binding) = bound_mut(&mut entries, token) {
                if let Kernel::Leaving(leaving) = &mut binding.kernel {
                    leaving.phase = phase;
                }
            }
        }
    }
}
