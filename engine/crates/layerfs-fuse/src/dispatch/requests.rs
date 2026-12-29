//! Per-mount request drain and failure custody. Receive workers run requests directly.
use super::{DispatchError, FailureView, MountWork, RequestDisposition, RequestFuture};
use layerfs_overlay::KernelMount;
use layerfs_vfs::ports::{mount::Fence, wait::wait};
use std::{
    any::Any,
    fmt,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Instant,
};
/// The most characters [`MountRequests::stopped_by`] answers.
const CAUSE_CHARS: usize = 512;
enum Failure {
    Request(Box<dyn std::error::Error + Send + Sync>),
    Panic {
        payload: Box<dyn Any + Send>,
        _future: RequestFuture,
    },
}
struct State {
    requests: u64,
    completed: u64,
    terminal: bool,
    failures: Vec<Failure>,
    threads: Vec<thread::Thread>,
    quiescent_waiters: usize,
    finished: bool,
}
impl State {
    fn work(&self) -> MountWork {
        MountWork {
            active: self.threads.len(),
            retained: self.failures.len(),
            requests: self.requests,
            completed: self.completed,
            terminal: self.terminal,
        }
    }
    fn retain(&mut self, failure: Failure) {
        self.failures.push(failure);
        self.terminal = true;
    }
}
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    fence: Fence,
}
#[derive(Clone)]
pub struct MountRequests {
    shared: Arc<Shared>,
    mount: KernelMount,
}
pub struct Received {
    mount: MountRequests,
    /// The receiving thread, named in the mount's state while it is active.
    thread: thread::ThreadId,
    active: bool,
}
pub struct RequestOwner {
    received: Received,
}
pub struct InputFailure {
    pub reason: DispatchError,
    _received: Received,
}
impl fmt::Debug for InputFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.reason.fmt(f)
    }
}
impl MountRequests {
    pub fn new(mount: KernelMount) -> Self {
        Self {
            mount,
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    requests: 0,
                    completed: 0,
                    terminal: false,
                    failures: Vec::new(),
                    threads: Vec::new(),
                    quiescent_waiters: 0,
                    finished: false,
                }),
                changed: Condvar::new(),
                fence: Fence::default(),
            }),
        }
    }
    pub fn identity(&self) -> KernelMount {
        self.mount
    }
    pub fn receive(&self) -> Result<Received, DispatchError> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| DispatchError::Failed)?;
        if state.finished {
            return Err(DispatchError::Stale);
        }
        if state.terminal {
            return Err(DispatchError::Stopped);
        }
        let current = thread::current();
        let thread = current.id();
        state.threads.push(current);
        state.requests = state.requests.saturating_add(1);
        Ok(Received {
            mount: self.clone(),
            thread,
            active: true,
        })
    }
    pub fn work(&self) -> Result<MountWork, DispatchError> {
        self.shared
            .state
            .lock()
            .map(|state| state.work())
            .map_err(|_| DispatchError::Failed)
    }
    pub fn fence(&self) -> Fence {
        self.shared.fence.clone()
    }
    pub fn stop_receive(&self) -> Result<(), DispatchError> {
        self.shared
            .state
            .lock()
            .map_err(|_| DispatchError::Failed)?
            .terminal = true;
        self.shared.changed.notify_all();
        Ok(())
    }
    pub fn stop_service(&self) -> Result<(), DispatchError> {
        self.stop_receive()?;
        self.shared.fence.stop();
        let threads = self
            .shared
            .state
            .lock()
            .map_err(|_| DispatchError::Failed)?
            .threads
            .clone();
        for thread in threads {
            thread.unpark();
        }
        Ok(())
    }
    /// Records an external terminal stop reason (such as a forced abort whose
    /// lazy detach left the mount in `/proc/self/mountinfo`) so `stopped_by()`
    /// reports the connection broken rather than healthy.
    pub fn mark_stopped(&self, reason: impl Into<String>) -> Result<(), DispatchError> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| DispatchError::Failed)?;
        if state.failures.is_empty() {
            state.retain(Failure::Request(Box::new(std::io::Error::other(
                reason.into(),
            ))));
        } else {
            state.terminal = true;
        }
        self.shared.changed.notify_all();
        Ok(())
    }
    /// Waits until no request is active or `deadline` elapses.
    ///
    /// Before receiving stops, this observes an idle point and new requests
    /// can still arrive.
    pub fn wait_quiescent(&self, deadline: Instant) -> Result<MountWork, DispatchError> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| DispatchError::Failed)?;
        if state.threads.is_empty() {
            return Ok(state.work());
        }
        state.quiescent_waiters += 1;
        while !state.threads.is_empty() && Instant::now() < deadline {
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| DispatchError::Failed)?
                .0;
        }
        state.quiescent_waiters -= 1;
        Ok(state.work())
    }
    /// The session has detached and joined its workers, or never mounted.
    /// Release errors and panicked futures outside the lock without retrying.
    pub fn finish(&self) -> Result<(), DispatchError> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| DispatchError::Failed)?;
        if !state.terminal || !state.threads.is_empty() {
            return Err(DispatchError::Busy);
        }
        state.finished = true;
        let failures = std::mem::take(&mut state.failures);
        drop(state);
        drop(failures);
        Ok(())
    }
    /// Why the mount stopped, as one bounded line: the cause of its first
    /// retained failure, None while it retains none. The innermost cause: the
    /// outer errors print the whole request.
    pub fn stopped_by(&self) -> Option<String> {
        self.inspect_failure(0, |failure| match failure {
            FailureView::Request(error) => {
                let mut cause: &dyn std::error::Error = error;
                while let Some(inner) = cause.source() {
                    cause = inner;
                }
                let line = cause.to_string().replace(char::is_control, " ");
                line.chars().take(CAUSE_CHARS).collect()
            }
            FailureView::Panic(_) => "a request panicked".to_owned(),
        })
        .ok()
    }
    pub fn inspect_failure<T>(
        &self,
        slot: usize,
        inspect: impl FnOnce(FailureView<'_>) -> T,
    ) -> Result<T, DispatchError> {
        let state = self
            .shared
            .state
            .lock()
            .map_err(|_| DispatchError::Failed)?;
        match state.failures.get(slot).ok_or(DispatchError::Stale)? {
            Failure::Request(error) => Ok(inspect(FailureView::Request(error.as_ref()))),
            Failure::Panic { payload, .. } => Ok(inspect(FailureView::Panic(payload.as_ref()))),
        }
    }
}
impl Received {
    fn finish_locked(active: &mut bool, current: thread::ThreadId, state: &mut State) -> bool {
        if !*active {
            return false;
        }
        *active = false;
        if let Some(index) = state
            .threads
            .iter()
            .position(|thread| thread.id() == current)
        {
            state.threads.swap_remove(index);
        }
        state.threads.is_empty() && state.quiescent_waiters != 0
    }
    pub fn request(self, input_bytes: usize) -> Result<RequestOwner, InputFailure> {
        if input_bytes > super::MAX_INPUT_BYTES {
            Err(InputFailure {
                reason: DispatchError::Capacity,
                _received: self,
            })
        } else {
            Ok(RequestOwner { received: self })
        }
    }
}
impl Drop for Received {
    fn drop(&mut self) {
        if self.active {
            let notify = {
                let mut state = self
                    .mount
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                Self::finish_locked(&mut self.active, self.thread, &mut state)
            };
            if notify {
                self.mount.shared.changed.notify_all();
            }
        }
    }
}
impl RequestOwner {
    pub fn serve(mut self, mut future: RequestFuture) -> Result<(), DispatchError> {
        let result = catch_unwind(AssertUnwindSafe(|| wait(future.as_mut())));
        let failure = match result {
            Ok(RequestDisposition::Complete) => {
                drop(future);
                None
            }
            Ok(RequestDisposition::Retained(error)) => {
                // Refuse further receives and preserve the original failure
                // before running the destructor outside the mount lock.
                self.received
                    .mount
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(Failure::Request(error));
                drop(future);
                // Received's drop releases the permit on return or unwind.
                return Ok(());
            }
            Err(payload) => Some(Failure::Panic {
                payload,
                _future: future,
            }),
        };
        let notify = {
            let mut state = self
                .received
                .mount
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(failure) = failure {
                state.retain(failure);
            } else {
                state.completed = state.completed.saturating_add(1);
            }
            Received::finish_locked(&mut self.received.active, self.received.thread, &mut state)
        };
        if notify {
            self.received.mount.shared.changed.notify_all();
        }
        Ok(())
    }
}
