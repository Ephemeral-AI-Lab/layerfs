//! The step times of one command a traced call runs (`LAYERFS_TRACE_STEP`,
//! the home's `trace` module): its caller [`begin`]s them on its thread before
//! the run and [`take`]s them after. A namespaces command marks its steps
//! (`exec.*`): `exec.start` ends when the command runs, `exec.run` when it
//! ended and its output is read. Not begun, a mark is one thread-local check.
use std::cell::RefCell;
use std::time::{Duration, Instant};

thread_local! {
    /// The last mark and the steps so far, while begun.
    static STEPS: RefCell<Option<Steps>> = const { RefCell::new(None) };
}

type Steps = (Instant, Vec<(String, Duration)>);

/// Starts timing this thread's command steps, from now.
pub fn begin() {
    STEPS.set(Some((Instant::now(), Vec::new())));
}

/// The steps timed since [`begin`], which stops timing them.
pub fn take() -> Vec<(String, Duration)> {
    STEPS.take().map(|(_, steps)| steps).unwrap_or_default()
}

/// Ends step `name`, the time since the last mark, and marks now.
#[cfg(target_os = "linux")]
pub(crate) fn mark(name: &str) {
    STEPS.with_borrow_mut(|steps| {
        if let Some((last, list)) = steps {
            let now = Instant::now();
            list.push((name.to_owned(), now - *last));
            *last = now;
        }
    });
}
