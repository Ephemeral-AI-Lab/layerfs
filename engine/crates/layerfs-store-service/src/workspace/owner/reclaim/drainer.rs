//! The one `layerfs-reclaim` thread of a Workspace roster. It takes queued
//! Workspaces in turn, one step each, and sleeps on a condition variable
//! while none has work: it never polls.
use super::{super::state::Shared, step};
use std::{
    collections::VecDeque,
    io,
    sync::{atomic::Ordering, Arc, Condvar, Mutex, MutexGuard, Weak},
    thread::JoinHandle,
};

#[derive(Default)]
struct Queue {
    /// Workspaces waiting for a turn, each at most once (`Shared::queued`).
    ready: VecDeque<Weak<Shared>>,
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
        let mut queue = self.queue();
        if queue.stopping
            || shared.retired.load(Ordering::Acquire)
            || shared.held.load(Ordering::Acquire) != 0
            || shared.queued.swap(true, Ordering::AcqRel)
        {
            return;
        }
        queue.ready.push_back(Arc::downgrade(shared));
        drop(queue);
        self.work.notify_one();
    }
    /// Takes a closing Workspace out for good: on return the thread holds no
    /// reference to it. Waits at most for the step in progress. The caller
    /// holds no Workspace lock.
    pub fn forget(&self, shared: &Shared) {
        shared.retired.store(true, Ordering::Release);
        let mut queue = self.queue();
        queue
            .ready
            .retain(|waiting| !std::ptr::eq(waiting.as_ptr(), shared));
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
        // A step's panic is caught and retained by its Workspace; a panic
        // anywhere else on the thread leaves nothing for this stop to report.
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
    fn run(&self) {
        loop {
            let shared = {
                let mut queue = self.queue();
                loop {
                    if queue.stopping {
                        return;
                    }
                    match queue.ready.pop_front() {
                        Some(next) => {
                            if let Some(shared) = next.upgrade() {
                                queue.running = Some(shared.namespace);
                                break shared;
                            }
                        }
                        None => {
                            queue = self.work.wait(queue).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                }
            };
            // Cleared before the turn: a later signal queues it again.
            shared.queued.store(false, Ordering::Release);
            if step::turn(&shared) {
                self.signal(&shared);
            }
            // Dropped before `forget` may return: the caller's references
            // are then the last, and the file is deleted on its thread.
            drop(shared);
            self.queue().running = None;
            self.released.notify_all();
        }
    }
}
