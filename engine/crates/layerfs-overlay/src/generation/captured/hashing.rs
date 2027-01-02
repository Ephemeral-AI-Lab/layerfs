//! Appended bytes hashed off the WRITE's critical path (layerfs-project#413).
//!
//! A followed file's BLAKE3 state lives in a [`Hashed`] that the engine's
//! one hashing thread extends. A WRITE that appends a large window to a file
//! a descriptor holds only queues the window, shared and not copied, and is
//! answered without waiting for BLAKE3. Whoever needs the state, a finish
//! that writes the digest or a copy of the followed state, settles it first:
//! it waits for the window the thread is hashing and hashes any still queued
//! itself, in order. A digest is therefore only ever taken over exactly the
//! followed bytes, and BLAKE3 still reads each appended byte once.
//!
//! Memory: the queued windows of one engine never hold more than
//! [`QUEUED_BYTES`] (2 MiB). A window that would pass it, a window shorter
//! than [`HANDOFF_BYTES`] and a window of a file the same job finishes are
//! hashed by their own WRITE, after that file's earlier windows. The queue
//! of a file no longer followed is dropped unhashed.
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError,
    },
    thread::JoinHandle,
};

/// Most appended bytes one engine keeps queued for its hashing thread:
/// eight write windows.
pub(crate) const QUEUED_BYTES: usize = 8 * crate::WRITE_WINDOW;
/// A window shorter than this is hashed by its WRITE: waking the thread
/// would cost about as much as hashing it.
pub(crate) const HANDOFF_BYTES: usize = 64 * 1024;

/// One queued window; its bytes leave the engine's budget when it drops.
struct Window {
    bytes: Arc<[u8]>,
    budget: Arc<AtomicUsize>,
}
impl Drop for Window {
    fn drop(&mut self) {
        self.budget.fetch_sub(self.bytes.len(), Ordering::AcqRel);
    }
}

struct State {
    /// None while one window is being hashed outside the lock.
    hasher: Option<blake3::Hasher>,
    queue: VecDeque<Window>,
    /// Hashing a window panicked: the state describes no byte sequence, and
    /// no digest is ever taken from it.
    failed: bool,
}

/// The BLAKE3 state of one followed file and its windows not yet in it.
pub(crate) struct Hashed {
    state: Mutex<State>,
    turned: Condvar,
}
impl Hashed {
    /// Starts from a state of the bytes already followed (the write that
    /// reached `DIGEST_FLOOR` hashes them with the window).
    pub(crate) fn from_hasher(hasher: blake3::Hasher) -> Self {
        Self::with(hasher, false)
    }
    fn with(hasher: blake3::Hasher, failed: bool) -> Self {
        Self {
            state: Mutex::new(State {
                hasher: Some(hasher),
                queue: VecDeque::new(),
                failed,
            }),
            turned: Condvar::new(),
        }
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// Hashes the queued windows in order. With `wait`, it returns once
    /// none is left and no thread is hashing one; without, it also returns
    /// when another thread holds the state, which then hashes the rest.
    fn run(&self, wait: bool) -> MutexGuard<'_, State> {
        let mut state = self.lock();
        loop {
            let Some(mut hasher) = state.hasher.take() else {
                if !wait {
                    return state;
                }
                state = self
                    .turned
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            };
            let Some(window) = state.queue.pop_front() else {
                state.hasher = Some(hasher);
                return state;
            };
            drop(state);
            let hashed = catch_unwind(AssertUnwindSafe(move || {
                hasher.update(&window.bytes);
                drop(window);
                hasher
            }));
            state = self.lock();
            match hashed {
                Ok(hasher) => state.hasher = Some(hasher),
                Err(_) => {
                    state.hasher = Some(blake3::Hasher::new());
                    state.failed = true;
                    state.queue.clear();
                }
            }
            self.turned.notify_all();
        }
    }
    /// Adds one appended window. With `queue`, a large window goes to the
    /// engine's thread while the budget allows; any other is hashed here,
    /// after the windows queued before it.
    pub(crate) fn append(self: &Arc<Self>, bytes: &Arc<[u8]>, queue: bool, worker: &Worker) {
        if queue && bytes.len() >= HANDOFF_BYTES {
            if let Some(window) = worker.reserve(bytes) {
                self.lock().queue.push_back(window);
                if !worker.notify(self) {
                    // No thread: the window is hashed here, with the rest.
                    drop(self.run(true));
                }
                return;
            }
        }
        let mut state = self.run(true);
        if state.failed {
            return;
        }
        if let Some(hasher) = state.hasher.as_mut() {
            if catch_unwind(AssertUnwindSafe(|| {
                hasher.update(bytes);
            }))
            .is_err()
            {
                state.failed = true;
            }
        }
    }
    /// The digest of every appended byte, once the queue is settled; None
    /// when hashing failed.
    pub(crate) fn digest(&self) -> Option<blake3::Hash> {
        let state = self.run(true);
        match (&state.hasher, state.failed) {
            (Some(hasher), false) => Some(hasher.finalize()),
            _ => None,
        }
    }
    /// An independent state of the same bytes, once the queue is settled.
    pub(crate) fn copy(&self) -> Self {
        let state = self.run(true);
        match &state.hasher {
            Some(hasher) => Self::with(hasher.clone(), state.failed),
            None => Self::with(blake3::Hasher::new(), true),
        }
    }
}

struct Thread {
    sender: mpsc::Sender<Arc<Hashed>>,
    handle: JoinHandle<()>,
}

/// One engine's hashing thread, started by its first queued window and
/// joined when the engine drops. Each notice names a state with a queued
/// window, so notices are bounded by the budget too.
#[derive(Default)]
pub(crate) struct Worker {
    budget: Arc<AtomicUsize>,
    thread: RefCell<Option<Thread>>,
    /// The thread could not be started: every window is hashed by its WRITE.
    unavailable: Cell<bool>,
}
impl Worker {
    fn reserve(&self, bytes: &Arc<[u8]>) -> Option<Window> {
        if self.unavailable.get() {
            return None;
        }
        // Only the engine's job thread adds to the budget.
        if self.budget.load(Ordering::Acquire) + bytes.len() > QUEUED_BYTES {
            return None;
        }
        self.budget.fetch_add(bytes.len(), Ordering::AcqRel);
        Some(Window {
            bytes: bytes.clone(),
            budget: self.budget.clone(),
        })
    }
    /// False when no thread takes the notice.
    fn notify(&self, hashed: &Arc<Hashed>) -> bool {
        let mut thread = self.thread.borrow_mut();
        if thread.is_none() {
            let (sender, receiver) = mpsc::channel();
            match std::thread::Builder::new()
                .name("layerfs-digest".into())
                .spawn(move || serve(receiver))
            {
                Ok(handle) => *thread = Some(Thread { sender, handle }),
                Err(_) => {
                    self.unavailable.set(true);
                    return false;
                }
            }
        }
        thread
            .as_ref()
            .is_some_and(|thread| thread.sender.send(hashed.clone()).is_ok())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(Thread { sender, handle }) = self.thread.get_mut().take() {
            drop(sender);
            let _ = handle.join();
        }
    }
}
fn serve(receiver: mpsc::Receiver<Arc<Hashed>>) {
    while let Ok(hashed) = receiver.recv() {
        if Arc::strong_count(&hashed) == 1 {
            // No followed state holds it any more: nothing reads its digest.
            hashed.lock().queue.clear();
            continue;
        }
        drop(hashed.run(false));
    }
}
