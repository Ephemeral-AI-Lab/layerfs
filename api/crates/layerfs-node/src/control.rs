//! Reserved Node dispatch capacity for Workspace cancellation.
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::Builder;

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct State {
    pending: VecDeque<Job>,
    reserved_busy: bool,
    closed: bool,
}

#[derive(Default)]
pub(crate) struct Control {
    state: Mutex<State>,
    ready: Condvar,
}

/// The reserved worker's turn at one job. Dropped when the job returns or
/// panics, it frees the worker for the next job.
struct ReservedTurnGuard<'a>(&'a Control);

impl Drop for ReservedTurnGuard<'_> {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reserved_busy = false;
    }
}

impl Control {
    pub(crate) fn reserve(self: &Arc<Self>) -> io::Result<()> {
        let control = Arc::clone(self);
        Builder::new()
            .name("layerfs-cancel".into())
            .spawn(move || control.run_reserved())
            .map(drop)
    }

    pub(crate) fn submit(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return false;
        }
        let needs_help = state.reserved_busy || !state.pending.is_empty();
        state.pending.push_back(Box::new(job));
        drop(state);
        self.ready.notify_one();

        if needs_help {
            // Admission happens once, above. An extra thread can claim the
            // next job when there is room. If none can start, the reserved
            // worker still owns progress on the same queue.
            let control = Arc::clone(self);
            let _ = Builder::new()
                .name("layerfs-cancel-assist".into())
                .spawn(move || control.run_one());
        }
        true
    }

    pub(crate) fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.pending.clear();
        self.ready.notify_one();
    }

    fn run_reserved(&self) {
        loop {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut state = self
                .ready
                .wait_while(state, |state| !state.closed && state.pending.is_empty())
                .unwrap_or_else(|e| e.into_inner());
            let Some(job) = state.pending.pop_front() else {
                return;
            };
            state.reserved_busy = true;
            let _turn = ReservedTurnGuard(self);
            drop(state);
            // A panicking job ends alone: this worker stays for the next
            // cancellation, which may have no thread of its own to start.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        }
    }

    fn run_one(&self) {
        let job = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .pop_front();
        if let Some(job) = job {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        }
    }
}
