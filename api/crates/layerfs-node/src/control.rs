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

impl Control {
    pub(crate) fn reserve(self: &Arc<Self>) -> io::Result<()> {
        let control = Arc::clone(self);
        Builder::new()
            .name("layerfs-cancel".into())
            .spawn(move || control.run_reserved())
            .map(drop)
    }

    pub(crate) fn submit(self: &Arc<Self>, job: impl FnOnce() + Send + 'static) -> bool {
        let mut state = self.state.lock().unwrap();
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
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.pending.clear();
        self.ready.notify_one();
    }

    fn run_reserved(&self) {
        loop {
            let state = self.state.lock().unwrap();
            let mut state = self
                .ready
                .wait_while(state, |state| !state.closed && state.pending.is_empty())
                .unwrap();
            let Some(job) = state.pending.pop_front() else {
                return;
            };
            state.reserved_busy = true;
            drop(state);
            job();
            self.state.lock().unwrap().reserved_busy = false;
        }
    }

    fn run_one(&self) {
        let job = self.state.lock().unwrap().pending.pop_front();
        if let Some(job) = job {
            job();
        }
    }
}
