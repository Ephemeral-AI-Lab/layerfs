//! Live progress of one transfer (#506 E4): its current phase, the bytes
//! done of the phase's total and, for a file stored as pieces, how many
//! pieces are done.
//!
//! A transfer runs on one thread. Its caller installs a [`Progress`] for
//! that thread with [`observe`]; the hashing loops, the request body and
//! reply loops and the piece loop report to it through [`begin`], [`add`]
//! and [`pieces`], which do nothing when none is installed. No thread is
//! added and nothing is retried.
use super::error::RemoteError;
use layerfs_home::reply::events::Stop;
use std::cell::RefCell;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Duration;

/// How often a transfer publishes byte counts.
pub const INTERVAL: Duration = Duration::from_millis(250);

/// Where a transfer reports its progress.
pub trait Progress: Send + Sync {
    /// A new phase starts, with its total bytes when known.
    fn begin(&self, phase: &'static str, total: Option<u64>);
    /// `bytes` more are done in the current phase.
    fn add(&self, bytes: u64);
    /// `done` of `of` pieces are done.
    fn pieces(&self, done: u64, of: u64);
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<dyn Progress>>> = const { RefCell::new(None) };
    static CURRENT_STOP: RefCell<Option<Stop>> = const { RefCell::new(None) };
}

/// Puts back the progress a scope replaced when it ends.
struct Restore(Option<Arc<dyn Progress>>, Option<Stop>, bool);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        CURRENT.with(|current| *current.borrow_mut() = previous);
        if self.2 {
            let prev_stop = self.1.take();
            CURRENT_STOP.with(|stop| *stop.borrow_mut() = prev_stop);
        }
    }
}

/// Runs `work` with `progress` receiving this thread's reports; the
/// previous one, if any, is restored after.
pub fn observe<T>(progress: Arc<dyn Progress>, work: impl FnOnce() -> T) -> T {
    let _restore = Restore(
        CURRENT.with(|current| current.borrow_mut().replace(progress)),
        None,
        false,
    );
    work()
}

/// Runs `work` with `progress` receiving reports and `stop` checked on this thread.
pub fn observe_stoppable<T>(
    progress: Arc<dyn Progress>,
    stop: Stop,
    work: impl FnOnce() -> T,
) -> T {
    let _restore = Restore(
        CURRENT.with(|current| current.borrow_mut().replace(progress)),
        CURRENT_STOP.with(|held| held.borrow_mut().replace(stop)),
        true,
    );
    work()
}

/// Runs `work` with no stop checked on this thread: for a request that
/// releases remote state (a multipart abort), sent whatever the stop says.
/// The progress stays; the stop, if any, is restored after.
pub fn unstoppable<T>(work: impl FnOnce() -> T) -> T {
    let _restore = Restore(
        CURRENT.with(|current| current.borrow().clone()),
        CURRENT_STOP.with(|stop| stop.borrow_mut().take()),
        true,
    );
    work()
}

/// Runs `work` with no progress on this thread; the current one, if any,
/// is restored after.
pub fn quiet<T>(work: impl FnOnce() -> T) -> T {
    let _restore = Restore(
        CURRENT.with(|current| current.borrow_mut().take()),
        None,
        false,
    );
    work()
}

/// Whether the current thread's transfer has a stop request set.
pub fn stopped() -> bool {
    CURRENT_STOP.with(|stop| stop.borrow().as_ref().is_some_and(Stop::requested))
}

/// Borrows the shared flag backing the current thread's stop request, if any.
pub fn stop_flag() -> Option<Arc<AtomicBool>> {
    CURRENT_STOP.with(|stop| stop.borrow().as_ref().map(Stop::share))
}

/// Returns `Err(RemoteError::Stopped)` when the current transfer was asked to stop.
pub fn check_stop() -> Result<(), RemoteError> {
    if stopped() {
        Err(RemoteError::Stopped)
    } else {
        Ok(())
    }
}

/// Checks `check_stop` once every 8 MiB transferred.
pub struct StopMeter {
    bytes: u64,
}

impl StopMeter {
    /// Check granularity: 8 MiB.
    pub const CHUNK: u64 = 8 << 20;

    /// Starts a meter with zero bytes seen.
    pub fn new() -> Self {
        Self { bytes: 0 }
    }

    /// Advances by `n` bytes and checks `check_stop` at each 8 MiB boundary.
    pub fn advance(&mut self, n: u64) -> Result<(), RemoteError> {
        self.bytes += n;
        if self.bytes >= Self::CHUNK {
            self.bytes %= Self::CHUNK;
            check_stop()?;
        }
        Ok(())
    }
}

impl Default for StopMeter {
    fn default() -> Self {
        Self::new()
    }
}

fn with(report: impl FnOnce(&dyn Progress)) {
    let current = CURRENT.with(|current| current.borrow().clone());
    if let Some(progress) = current {
        report(progress.as_ref());
    }
}

/// Starts `phase` on this thread's progress, if any.
pub fn begin(phase: &'static str, total: Option<u64>) {
    with(|progress| progress.begin(phase, total));
}

/// Adds `bytes` to this thread's current phase, if any.
pub fn add(bytes: u64) {
    with(|progress| progress.add(bytes));
}

/// Reports `done` of `of` pieces to this thread's progress, if any.
pub fn pieces(done: u64, of: u64) {
    with(|progress| progress.pieces(done, of));
}
