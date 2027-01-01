//! Linux FUSE teardown helpers: transfer a live session to forced detach,
//! report `unmount:still_mounted`, and defer blocked drain cleanup. No FUSE
//! `Retained` state exists: a mount is either gone or reported still mounted.
use super::super::{registry::bound_mut, Failure, Service};
use super::forced::STILL_MOUNTED;
use layerfs_fuse::mount::AbortWrite;
use layerfs_protocol::daemon::{AbortDisposition, ControlCode, WorkspaceToken};

pub(super) fn still_mounted_refusal(detail: String) -> Failure {
    Failure::kernel(ControlCode::Failed, STILL_MOUNTED, detail)
}

pub(super) fn abort_disposition(abort: Option<AbortWrite>) -> AbortDisposition {
    match abort {
        Some(AbortWrite::Written) => AbortDisposition::Written,
        Some(AbortWrite::Short(_)) => AbortDisposition::Short,
        Some(AbortWrite::Failed(_)) | None => AbortDisposition::Failed,
    }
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
}
