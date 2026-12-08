//! Per-mount request drain and failure custody. Receive workers run requests directly.
use super::{DispatchError, FailureView, MountWork, RequestDisposition, RequestFuture};
use layerfs_overlay::KernelMount;
use layerfs_vfs::ports::mount::Fence;
use std::{
    any::Any,
    fmt,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Arc, Condvar, Mutex},
    task::{Context, Poll, Wake, Waker},
    thread,
    time::Instant,
};
enum Failure {
    Request(Box<dyn std::error::Error + Send + Sync>),
    Panic {
        payload: Box<dyn Any + Send>,
        _future: RequestFuture,
    },
}
struct State {
    work: MountWork,
    failures: Vec<Failure>,
    threads: Vec<thread::Thread>,
    quiescent_waiters: usize,
    finished: bool,
}
impl State {
    fn retain(&mut self, failure: Failure) {
        self.failures.push(failure);
        self.work.retained += 1;
        self.work.terminal = true;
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
struct Current(thread::Thread);
impl Wake for Current {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}
// A stale thread-local waker can only cause an extra poll: it unparks the same
// thread that main's per-request waker would, and the park loop re-polls.
thread_local! {
    static THREAD_WAKER: Waker = Waker::from(Arc::new(Current(thread::current())));
}
impl MountRequests {
    pub fn new(mount: KernelMount) -> Self {
        Self {
            mount,
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    work: MountWork::default(),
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
        if state.work.terminal {
            return Err(DispatchError::Stopped);
        }
        state.threads.push(thread::current());
        state.work.active += 1;
        state.work.requests = state.work.requests.saturating_add(1);
        Ok(Received {
            mount: self.clone(),
            active: true,
        })
    }
    pub fn work(&self) -> Result<MountWork, DispatchError> {
        self.shared
            .state
            .lock()
            .map(|state| state.work)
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
            .work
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
        if state.work.active == 0 {
            return Ok(state.work);
        }
        state.quiescent_waiters += 1;
        while state.work.active != 0 && Instant::now() < deadline {
            state = self
                .shared
                .changed
                .wait_timeout(state, deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| DispatchError::Failed)?
                .0;
        }
        state.quiescent_waiters -= 1;
        Ok(state.work)
    }
    pub fn finish(&self) -> Result<(), DispatchError> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| DispatchError::Failed)?;
        if !state.work.terminal || state.work.active != 0 || state.work.retained != 0 {
            return Err(DispatchError::Busy);
        }
        state.finished = true;
        Ok(())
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
    fn finish_locked(active: &mut bool, state: &mut State) -> bool {
        if !*active {
            return false;
        }
        *active = false;
        state.work.active -= 1;
        let current = thread::current().id();
        if let Some(index) = state
            .threads
            .iter()
            .position(|thread| thread.id() == current)
        {
            state.threads.swap_remove(index);
        }
        state.work.active == 0 && state.quiescent_waiters != 0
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
                Self::finish_locked(&mut self.active, &mut state)
            };
            if notify {
                self.mount.shared.changed.notify_all();
            }
        }
    }
}
impl RequestOwner {
    /// Serves `future` on the calling thread until it answers. Once the
    /// request's failure is recorded and the mount refuses further receives,
    /// `on_retained` runs, then `on_panic` for a panicked poll. Both run
    /// before the future is dropped (a panicked future is never dropped) and
    /// while the request still holds its receive unit, so no drain observes
    /// the mount idle before they finish. A hook that panics itself is kept
    /// here: the other hook still runs, so the reply is always sent.
    pub fn serve_with(
        mut self,
        mut future: RequestFuture,
        on_panic: impl FnOnce(),
        on_retained: impl FnOnce(),
    ) -> Result<(), DispatchError> {
        let result = THREAD_WAKER.with(|waker| {
            let mut context = Context::from_waker(waker);
            catch_unwind(AssertUnwindSafe(|| loop {
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(result) => break result,
                    Poll::Pending => thread::park(),
                }
            }))
        });
        let failure = match result {
            Ok(RequestDisposition::Complete) => {
                drop(future);
                None
            }
            Ok(RequestDisposition::Retained(error)) => {
                // Refuse further receives and preserve the original failure
                // before running the hook and the destructor outside the mount
                // lock, each still behind the request's receive unit.
                self.received
                    .mount
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(Failure::Request(error));
                hooked(on_retained);
                drop(future);
                // Received's drop releases the permit on return or unwind.
                return Ok(());
            }
            Err(payload) => Some(Failure::Panic {
                payload,
                _future: future,
            }),
        };
        let Some(failure) = failure else {
            let notify = {
                let mut state = self
                    .received
                    .mount
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                state.work.completed = state.work.completed.saturating_add(1);
                Received::finish_locked(&mut self.received.active, &mut state)
            };
            if notify {
                self.received.mount.shared.changed.notify_all();
            }
            return Ok(());
        };
        // The panicked future stays undropped with its failure; the hooks
        // run once the mount refuses further receives and before this request
        // gives up its receive unit.
        self.received
            .mount
            .shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(failure);
        hooked(on_retained);
        hooked(on_panic);
        Ok(())
    }
}
/// Runs one hook of a retained or panicked request. One that panics itself
/// is kept here, so the hook after it, which sends the reply, still runs.
fn hooked(hook: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(hook));
}
