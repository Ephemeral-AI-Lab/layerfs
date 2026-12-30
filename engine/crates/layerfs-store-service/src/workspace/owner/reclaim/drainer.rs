//! The one `layerfs-reclaim` thread of a Workspace roster. It takes queued
//! Workspaces in turn, one step each, and sleeps on a condition variable
//! while none has work: it never polls.
use super::{super::state::Shared, step};
use std::{
    io,
    sync::{atomic::Ordering, Arc, Condvar, Mutex, MutexGuard, Weak},
    thread::JoinHandle,
};

#[derive(Default)]
struct Queue {
    /// Workspaces waiting for a turn, each at most once.
    ready: hashlink::LinkedHashMap<i64, Weak<Shared>>,
    /// The namespace whose Workspace the thread holds now.
    running: Option<i64>,
    stopping: bool,
}
/// Its lock is only ever taken alone or under a Workspace lock: the thread
/// never takes a Workspace lock while it holds this one.
#[derive(Default)]
pub struct Reclaimer {
    queue: Mutex<Queue>,
    /// A Workspace was queued, or the thread was asked to stop.
    work: Condvar,
    /// The thread let go of a Workspace.
    released: Condvar,
    thread: Mutex<Option<JoinHandle<()>>>,
}
impl Reclaimer {
    pub fn start() -> io::Result<Arc<Self>> {
        let reclaimer = Arc::new(Self::default());
        let served = reclaimer.clone();
        let thread = std::thread::Builder::new()
            .name("layerfs-reclaim".into())
            .spawn(move || served.run())?;
        *reclaimer.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(thread);
        Ok(reclaimer)
    }
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Queues one Workspace for a turn. It never waits for maintenance. A
    /// closing or held Workspace is not queued.
    pub fn signal(&self, shared: &Arc<Shared>) {
        if shared.held.load(Ordering::Acquire) != 0 || shared.stopping.load(Ordering::Acquire) {
            return;
        }
        // A namespace is unique for the roster's lifetime. Duplicate wakes
        // must not move a waiting workspace to the back of the queue.
        let mut queue = self.queue();
        if queue.stopping
            || shared.stopping.load(Ordering::Acquire)
            || queue.ready.contains_key(&shared.namespace)
        {
            return;
        }
        queue.ready.insert(shared.namespace, Arc::downgrade(shared));
        drop(queue);
        self.work.notify_one();
    }
    /// An active turn may still own disposals after releasing the job lock.
    pub fn running(&self, namespace: i64) -> bool {
        self.queue
            .try_lock()
            .map_or(true, |queue| queue.running == Some(namespace))
    }
    /// Takes a closing Workspace out for good: on return the thread holds no
    /// reference to it. Waits at most for the step in progress. The caller
    /// holds no Workspace lock.
    pub fn forget(&self, shared: &Shared) {
        shared.stopping.store(true, Ordering::Release);
        let mut queue = self.queue();
        queue.ready.remove(&shared.namespace);
        while queue.running == Some(shared.namespace) {
            queue = self.released.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }
    /// Ends and joins the thread. Later signals queue nothing.
    pub fn stop(&self) {
        {
            let mut queue = self.queue();
            queue.stopping = true;
            queue.ready.clear();
        }
        self.work.notify_all();
        let thread = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Iteration and step panics are caught and recorded so this stop still joins cleanly.
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
    fn next_ready(&self) -> Option<RunningGuard<'_>> {
        let mut queue = self.queue();
        loop {
            if queue.stopping {
                return None;
            }
            match queue.ready.pop_front() {
                Some((_, next)) => {
                    if let Some(shared) = next.upgrade() {
                        queue.running = Some(shared.namespace);
                        return Some(RunningGuard {
                            drainer: self,
                            shared: Some(shared),
                        });
                    }
                }
                None => {
                    queue = self.work.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
    fn run(&self) {
        loop {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(guard) = self.next_ready() else {
                    return false;
                };
                let shared = guard.shared.as_ref().expect("held by RunningGuard");
                #[cfg(feature = "daemon-fault")]
                super::fault::hit(super::fault::FaultPoint::TurnLoop);
                if step::turn(shared) {
                    self.signal(shared);
                }
                drop(guard);
                true
            }));
            match outcome {
                Ok(true) => {}
                Ok(false) => return,
                Err(_) => {
                    self.queue.clear_poison();
                }
            }
        }
    }
}
struct RunningGuard<'a> {
    drainer: &'a Reclaimer,
    shared: Option<Arc<Shared>>,
}
impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.take() {
            if std::thread::panicking() {
                let mut state = match shared.state.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => {
                        shared.state.clear_poison();
                        poisoned.into_inner()
                    }
                };
                let cause = layerfs_overlay::OverlayError::Invalid("reclaim turn panicked");
                shared.break_with(&mut state, super::super::jobs::OwnerError::Overlay(cause));
                shared.leave(state);
            }
            // Drop `shared` before `queue.running` clears so `forget` returns only
            // when the caller holds the last references and deletes the overlay file.
            drop(shared);
        }
        self.drainer.queue.clear_poison();
        self.drainer.queue().running = None;
        self.drainer.released.notify_all();
    }
}
