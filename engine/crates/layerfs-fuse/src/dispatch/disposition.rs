//! Fixed startup resources and exact terminal request/worker dispositions.
use std::{any::Any, error::Error, fmt, future::Future, pin::Pin};

/// Plain receive workers per Workspace, sized once when its session attaches.
/// Two is the floor on a single-CPU or failed CPU query; sixteen bounds each
/// mount's sleeping threads and receive buffers. Requests run inline on their
/// receive worker.
pub fn receive_slots() -> usize {
    const MIN_WORKERS: usize = 2;
    const MAX_WORKERS: usize = 16;
    std::thread::available_parallelism()
        .map_or(MIN_WORKERS, std::num::NonZeroUsize::get)
        .clamp(MIN_WORKERS, MAX_WORKERS)
}
/// Largest input a FUSE request carries: this router's own write and read
/// window plus room for its headers. It stays the 128 KiB window the mount
/// negotiates as `max_write`, independent of the larger NFS transfer window:
/// the kernel never sends a request above `max_write`, so one receive slot
/// keeps a 128 KiB buffer per Workspace.
pub const MAX_INPUT_BYTES: usize = layerfs_overlay::READ_WINDOW + 2 * 255;

/// Completion means original reply/result/source consumers are disposed. A
/// retained error must itself keep the operation's original inputs and custody.
pub enum RequestDisposition {
    Complete,
    Retained(Box<dyn Error + Send + Sync>),
}
pub type RequestFuture = Pin<Box<dyn Future<Output = RequestDisposition> + Send>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DispatchError {
    InvalidConfig,
    Capacity,
    DuplicateMount,
    Stale,
    Stopped,
    Busy,
    Failed,
}
impl fmt::Display for DispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "kernel dispatch: {self:?}")
    }
}
impl Error for DispatchError {}

pub enum FailureView<'a> {
    Request(&'a (dyn Error + Send + Sync + 'static)),
    Panic(&'a (dyn Any + Send)),
}
