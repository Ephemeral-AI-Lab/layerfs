//! The threads that fetch behind the reads (layerfs-project#413). A stream
//! fetches one step after another, so its fetches run on one thread that
//! waits for the next instead of a thread each: a new thread per fetch
//! started on another core with an allocator arena of its own, which cost a
//! mounted sequential read half as much CPU again.
//!
//! A thread is kept for its cache's life. What a fetch brings into the cache
//! is allocated in its thread's arena, and an arena keeps what is freed in
//! it. A daemon's threads share its arenas, so a new thread is given the next
//! one each time: threads that ended between two reads of a large file left
//! one more arena as large as the cache behind with every read. There are
//! only as many threads as fetches ran at once, which the cache's allowance
//! limits (`start_behind`), not the number of followed streams, and a fetch
//! takes the idle one started first: reads of one stream at a time always
//! fetch on the same thread, whatever ran before them.
//! What several streams at once left in more arenas, or in one that grew,
//! goes back when the reads pause: a thread idle for [`PAUSE`] says so once
//! ([`Fetchers::on_pause`]), and the daemon then has the heap trimmed.
//!
//! A fetch lists its thread as idle ([`Listing`]) before anyone can see that
//! it ended: a read it woke planned the stream's next fetch before the thread
//! was listed, and started another. A waiting thread holds no fetch, client,
//! Store reader or cache, and ends when the cache is dropped.
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

/// How long a thread waits for its next fetch before it reports a pause:
/// longer than a reader takes between two steps.
const PAUSE: Duration = Duration::from_secs(1);

type Fetch = Box<dyn FnOnce(Listing) + Send>;

/// A fetch, with the way back to the thread that runs it: a thread keeps none
/// itself, so one that waits ends once the list lets go of it.
struct Job {
    fetch: Fetch,
    thread: Sender<Job>,
}

/// The threads of one cache's fetches.
#[derive(Default)]
pub(crate) struct Fetchers {
    idle: Arc<Idle>,
}
/// Lists the thread of the fetch it was given to as idle when it is dropped.
/// A fetch drops it as it ends, once it holds nothing that could keep the
/// next one waiting: that one may be another reader's, and is queued until
/// this one returns. A thread that panics ends, so it is not listed; one that
/// panics after it was drops the fetch queued for it unrun.
pub(crate) struct Listing {
    idle: Arc<Idle>,
    number: u64,
    thread: Sender<Job>,
}
impl Drop for Listing {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let listed = (self.number, self.thread.clone());
            self.idle.threads().idle.push(listed);
        }
    }
}
#[derive(Default)]
struct Threads {
    /// The idle ones, each with its own queue, by the order they started in.
    idle: Vec<(u64, Sender<Job>)>,
    started: u64,
}
#[derive(Default)]
struct Idle {
    /// A leaf lock: nothing is taken, sent or run while it is held.
    threads: Mutex<Threads>,
    /// What a pause is reported to. It is called with no lock held.
    paused: OnceLock<Box<dyn Fn() + Send + Sync>>,
}
impl Idle {
    fn threads(&self) -> MutexGuard<'_, Threads> {
        self.threads.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// Takes the idle thread that started first.
    fn take(&self) -> Option<Sender<Job>> {
        let mut threads = self.threads();
        let first = (0..threads.idle.len()).min_by_key(|at| threads.idle[*at].0)?;
        Some(threads.idle.swap_remove(first).1)
    }
}
impl Fetchers {
    /// Calls `paused` from now on whenever one of these threads has had no
    /// fetch for [`PAUSE`], once per pause; only the first call is kept.
    pub(crate) fn on_pause(&self, paused: Box<dyn Fn() + Send + Sync>) {
        let _ = self.idle.paused.set(paused);
    }
    /// Runs `fetch` on an idle thread, or on a new one. One that cannot
    /// start drops `fetch` without running it and returns `false`.
    pub(crate) fn run(&self, mut fetch: Fetch) -> bool {
        if let Some(thread) = self.idle.take() {
            let job = Job {
                fetch,
                thread: thread.clone(),
            };
            // An idle thread waits for as long as it is listed, so this is
            // taken unless it panicked after it was.
            match thread.send(job) {
                Ok(()) => return true,
                Err(mpsc::SendError(job)) => fetch = job.fetch,
            }
        }
        let idle = self.idle.clone();
        let number = {
            let mut threads = idle.threads();
            threads.started += 1;
            threads.started
        };
        let (thread, jobs) = mpsc::channel::<Job>();
        let mut job = Job { fetch, thread };
        let serve = move || loop {
            (job.fetch)(Listing {
                idle: idle.clone(),
                number,
                thread: job.thread,
            });
            let next = match jobs.recv_timeout(PAUSE) {
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(paused) = idle.paused.get() {
                        paused();
                    }
                    jobs.recv().ok()
                }
                next => next.ok(),
            };
            match next {
                Some(next) => job = next,
                None => return,
            }
        };
        std::thread::Builder::new()
            .name("layerfs-read-ahead".to_owned())
            .spawn(serve)
            .is_ok()
    }
}
impl Drop for Fetchers {
    /// Lets go of every thread, which ends it. All are listed: a running
    /// fetch holds the cache until its thread is.
    fn drop(&mut self) {
        let idle = std::mem::take(&mut self.idle.threads().idle);
        drop(idle);
    }
}
