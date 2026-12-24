//! The export's ordered stream (layerfs-project#405). The walk and its
//! readers run on threads of their own, each reader through a Store session
//! of its own, and emit `tree::Record` parts out of turn. The calling thread
//! gives the parts to the writer in the order the strict writer needs: every
//! folder before what is below it, and a folder's own metadata after all of
//! it. Both queues between the threads are bounded.
use layerfs_content::AuthenticatedObjects;
use layerfs_home::reply::outcome::{refused, stopped};
use layerfs_protocol::sdk::SdkRefusal;
use layerfs_storage::ReadCache;
use layerfs_store_service::filesystem::cache::Cached;
use layerfs_store_service::lookup;
use layerfs_store_service::store::PortError;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::Scope;
use std::time::Duration;

use super::read::{read_run, Job, Leaf};
use super::walk::{walk, Closed, Counts, Intake, PinnedSnapshot};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Readers at most, each on a thread of its own with a Store session of its own.
const READERS: usize = 4;

/// Jobs waiting for a reader at most. With that many waiting every reader
/// is started, and the walk reads a job it cannot queue itself.
const QUEUED_JOBS: usize = 16;

/// Reading work queued, in whole files, that starts a reader before the
/// queue is full: one such share for each reader started already. A small
/// export never queues that much and starts none.
const WAIT_TO_READ: usize = 64;

/// Batch jobs one reader takes at once, so their whole-file roots are read
/// in one set of demands.
const RUN_JOBS: usize = 4;

/// Record parts waiting for the writer at most, and their bytes at most.
const QUEUED_PARTS: usize = 8;
const QUEUED_BYTES: usize = 16 << 20;

/// How long the writer's thread waits for a part before it looks at the
/// stop flag again.
const POLL: Duration = Duration::from_millis(200);

/// Streams the pinned snapshot's records to `on_part` in the writer's
/// order; what the stream produced. `stop` ends it `Stopped`, between two
/// parts. One file or symlink is read here, with no second session.
pub(super) fn stream_snapshot(
    pinned: &PinnedSnapshot,
    stop: &AtomicBool,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<Counts> {
    if let Some(name) = pinned.entry() {
        let cached = Cached::new(&pinned.reader)?;
        let start = &pinned.start;
        let leaf = Leaf {
            rel: name.to_vec(),
            value: start.value,
            prior: start.prior,
            length: pinned.total.unwrap_or(0),
        };
        let job = Job::Batch {
            folder: 0,
            leaves: vec![leaf],
        };
        let mut sink = |part: Vec<u8>, _: &[u64]| {
            if stop.load(Ordering::Acquire) {
                return Err(stopped(Some("export"), false, None));
            }
            on_part(&part)
        };
        return read_run(&[job], &cached, pinned.build, &mut sink);
    }
    Pipeline::new(pinned).stream(stop, on_part)
}

/// What the writer's thread found in the tail.
enum Found {
    Item(Tail),
    Ended,
    /// Nothing for a while: the stop flag is looked at again.
    Quiet,
    Failed(SdkRefusal),
}

/// What a reader or the walk produced, for the writer's thread.
enum Tail {
    /// Records of entries, then the jobs whose last record the part holds.
    Entries { part: Vec<u8>, finished: Vec<u64> },
    /// A folder's own metadata. From here its jobs and the folders below it
    /// are counted, and the metadata is written once all of them are.
    Folder {
        id: u64,
        parent: Option<u64>,
        jobs: usize,
        part: Vec<u8>,
    },
}

/// A folder whose metadata waits for its jobs and the folders below it.
#[derive(Default)]
struct Pending {
    parent: Option<u64>,
    /// Jobs done, and those the folder has.
    done: usize,
    jobs: Option<usize>,
    /// Folders below it whose metadata is not written yet.
    below: usize,
    meta: Option<Vec<u8>>,
}

struct Queue<T> {
    items: VecDeque<T>,
    bytes: usize,
    closed: bool,
}

/// One bounded hand-over between the export's threads.
struct Lane<T> {
    queue: Mutex<Queue<T>>,
    changed: Condvar,
    /// At most this many items, holding at most this many bytes.
    bounds: (usize, usize),
    bytes_of: fn(&T) -> usize,
}

impl<T> Lane<T> {
    fn new(items: usize, bytes: usize, bytes_of: fn(&T) -> usize) -> Self {
        Self {
            queue: Mutex::new(Queue {
                items: VecDeque::new(),
                bytes: 0,
                closed: false,
            }),
            changed: Condvar::new(),
            bounds: (items, bytes),
            bytes_of,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue<T>> {
        self.queue
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn full(&self, queue: &Queue<T>, item: &T) -> bool {
        queue.items.len() >= self.bounds.0
            || queue.bytes.saturating_add((self.bytes_of)(item)) > self.bounds.1
    }

    fn put(&self, queue: &mut Queue<T>, item: T) {
        queue.bytes += (self.bytes_of)(&item);
        queue.items.push_back(item);
        self.changed.notify_all();
    }

    fn take(&self, queue: &mut Queue<T>) -> Option<T> {
        let item = queue.items.pop_front()?;
        queue.bytes -= (self.bytes_of)(&item);
        self.changed.notify_all();
        Some(item)
    }

    /// Puts `item` at the end; it comes back while that would pass the bound.
    fn offer(&self, item: T) -> Option<T> {
        let mut queue = self.lock();
        if queue.closed || self.full(&queue, &item) {
            return Some(item);
        }
        self.put(&mut queue, item);
        None
    }

    /// Puts `item` at the end, waiting while the lane is full.
    fn push(&self, pipeline: &Pipeline<'_>, item: T) -> Result<()> {
        let mut queue = self.lock();
        while self.full(&queue, &item) {
            pipeline.check()?;
            queue = self
                .changed
                .wait(queue)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        pipeline.check()?;
        self.put(&mut queue, item);
        Ok(())
    }

    fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }
}

pub(super) struct Pipeline<'a> {
    pinned: &'a PinnedSnapshot,
    cancelled: AtomicBool,
    /// The first failure of the walk or of a reader.
    failure: Mutex<Option<SdkRefusal>>,
    jobs: Lane<Job>,
    tail: Lane<Tail>,
    /// Walk and reader threads not ended yet, the walk counted from the
    /// start: the last to end closes the tail.
    producers: AtomicUsize,
    /// What the walk and the readers produced.
    tally: Mutex<Counts>,
}

impl<'a> Pipeline<'a> {
    fn new(pinned: &'a PinnedSnapshot) -> Self {
        Self {
            pinned,
            cancelled: AtomicBool::new(false),
            failure: Mutex::new(None),
            jobs: Lane::new(QUEUED_JOBS, usize::MAX, Job::weight),
            tail: Lane::new(QUEUED_PARTS, QUEUED_BYTES, |tail| match tail {
                Tail::Entries { part, .. } | Tail::Folder { part, .. } => {
                    part.capacity().max(part.len())
                }
            }),
            producers: AtomicUsize::new(1),
            tally: Mutex::new(Counts::default()),
        }
    }

    fn stream(
        &self,
        stop: &AtomicBool,
        on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Counts> {
        std::thread::scope(|scope| {
            // A panic in the writer's thread ends the walk and the readers
            // too: they end before this scope does.
            let _leaving = Leaving(self);
            let streamed = match std::thread::Builder::new()
                .name("layerfs-export-walk".to_owned())
                .spawn_scoped(scope, || self.walk_thread(scope))
            {
                Ok(_) => self.sequence(stop, on_part),
                Err(error) => Err(unavailable("walk", &error)),
            };
            // The writer's failure, or a stop, ends them the same way.
            if streamed.is_err() {
                self.halt(None);
            }
            streamed
        })?;
        let tally = self
            .tally
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        Ok(Counts {
            files: tally.files,
            directories: tally.directories,
            symlinks: tally.symlinks,
            bytes: tally.bytes,
        })
    }

    fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(self.failure())
        } else {
            Ok(())
        }
    }

    fn failure(&self) -> SdkRefusal {
        self.failure
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
            .unwrap_or_else(|| stopped(Some("export"), false, None))
    }

    /// Ends the walk and the readers. The first failure is the export's.
    fn halt(&self, refusal: Option<SdkRefusal>) {
        if let Ok(mut first) = self.failure.lock() {
            first.get_or_insert(refusal.unwrap_or_else(|| stopped(Some("export"), false, None)));
        }
        self.cancelled.store(true, Ordering::Release);
        // Each lane is locked once after the flag: a thread that looked at the
        // flag under that lock before is waiting on it now, and wakes.
        drop(self.jobs.lock());
        drop(self.tail.lock());
        self.jobs.changed.notify_all();
        self.tail.changed.notify_all();
    }

    fn walk_thread<'s>(&'s self, scope: &'s Scope<'s, '_>)
    where
        'a: 's,
    {
        let _producer = Producer(self);
        if let Err(refusal) = self.walk(scope) {
            self.halt(Some(refusal));
        }
    }

    fn walk<'s>(&'s self, scope: &'s Scope<'s, '_>) -> Result<()>
    where
        'a: 's,
    {
        let mut walking = Walking {
            pipeline: self,
            scope,
            started: 0,
            lengths: ReadCache::new()
                .map_err(|error| lookup::content(PortError::Storage(error).object_demand()))?,
        };
        let walked = walk(self.pinned, &mut walking)?;
        self.tally
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .directories = walked.directories;
        Ok(())
    }

    /// The next run of jobs, when one is queued.
    fn take_run(&self) -> Result<Option<Vec<Job>>> {
        let mut queue = self.jobs.lock();
        self.check()?;
        let run = take_run(&mut queue);
        drop(queue);
        self.jobs.changed.notify_all();
        Ok(run)
    }

    /// The next run of jobs for a reader, waiting for one while the walk
    /// goes on; `None` once the walk ended and nothing is left.
    fn take(&self) -> Result<Option<Vec<Job>>> {
        let mut queue = self.jobs.lock();
        loop {
            self.check()?;
            if let Some(run) = take_run(&mut queue) {
                drop(queue);
                self.jobs.changed.notify_all();
                return Ok(Some(run));
            }
            if queue.closed {
                return Ok(None);
            }
            queue = self
                .jobs
                .changed
                .wait(queue)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }

    /// The reading work queued, in whole files ([`Job::weight`]).
    fn queued(&self) -> usize {
        self.jobs.lock().bytes
    }

    /// Jobs waiting for a reader: no more readers start than there are.
    fn waiting(&self) -> usize {
        self.jobs.lock().items.len()
    }

    fn spawn_reader<'s>(&'s self, scope: &'s Scope<'s, '_>) -> Result<()>
    where
        'a: 's,
    {
        self.producers.fetch_add(1, Ordering::AcqRel);
        match std::thread::Builder::new()
            .name("layerfs-export-read".to_owned())
            .spawn_scoped(scope, || self.read_thread())
        {
            Ok(_) => Ok(()),
            Err(error) => {
                self.producers.fetch_sub(1, Ordering::AcqRel);
                Err(unavailable("reader", &error))
            }
        }
    }

    fn read_thread(&self) {
        let _producer = Producer(self);
        if let Err(refusal) = self.read_sessions() {
            self.halt(Some(refusal));
        }
    }

    /// Reads runs until the walk ended, through a session of this thread's
    /// own, which closes when this returns.
    fn read_sessions(&self) -> Result<()> {
        let call = self.pinned.store.call_reader().map_err(demand)?;
        let ports = self.pinned.store.call_ports(&call, self.pinned.scope);
        let read = Cached::new(&ports).and_then(|cached| {
            while let Some(run) = self.take()? {
                self.read(&run, &cached)?;
            }
            Ok(())
        });
        drop(ports);
        drop(call);
        read
    }

    /// Reads `run` through `reader` and queues its parts.
    fn read(&self, run: &[Job], reader: &dyn AuthenticatedObjects) -> Result<()> {
        let produced = read_run(run, reader, self.pinned.build, &mut |part, finished| {
            self.entries(part, finished.to_vec())
        })?;
        let mut tally = self
            .tally
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        tally.files += produced.files;
        tally.symlinks += produced.symlinks;
        tally.bytes += produced.bytes;
        Ok(())
    }

    fn entries(&self, part: Vec<u8>, finished: Vec<u64>) -> Result<()> {
        self.tail.push(self, Tail::Entries { part, finished })
    }

    fn closed(&self, folder: Closed) -> Result<()> {
        self.tail.push(
            self,
            Tail::Folder {
                id: folder.id,
                parent: folder.parent,
                jobs: folder.jobs,
                part: folder.meta,
            },
        )
    }

    /// The writer's thread: hands the parts to `on_part` in the writer's
    /// order until the stream ends.
    fn sequence(
        &self,
        stop: &AtomicBool,
        on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut folders: HashMap<u64, Pending> = HashMap::new();
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(stopped(Some("export"), false, None));
            }
            match self.tail.next(self) {
                Found::Item(Tail::Entries { part, finished }) => {
                    if !part.is_empty() {
                        on_part(&part)?;
                    }
                    for id in finished {
                        folders.entry(id).or_default().done += 1;
                        settle(&mut folders, id, on_part)?;
                    }
                }
                Found::Item(Tail::Folder {
                    id,
                    parent,
                    jobs,
                    part,
                }) => {
                    let pending = folders.entry(id).or_default();
                    pending.parent = parent;
                    pending.jobs = Some(jobs);
                    pending.meta = Some(part);
                    if let Some(parent) = parent {
                        folders.entry(parent).or_default().below += 1;
                    }
                    settle(&mut folders, id, on_part)?;
                }
                Found::Ended => break,
                Found::Quiet => continue,
                Found::Failed(refusal) => return Err(refusal),
            }
        }
        debug_assert!(folders.is_empty(), "every folder's metadata was written");
        Ok(())
    }
}

impl Lane<Tail> {
    /// The next part for the writer's thread, waiting up to [`POLL`].
    fn next(&self, pipeline: &Pipeline<'_>) -> Found {
        let mut queue = self.lock();
        loop {
            if let Some(item) = self.take(&mut queue) {
                return Found::Item(item);
            }
            if pipeline.cancelled.load(Ordering::Acquire) {
                return Found::Failed(pipeline.failure());
            }
            if queue.closed {
                return Found::Ended;
            }
            let (waited, timed_out) = self
                .changed
                .wait_timeout(queue, POLL)
                .unwrap_or_else(|poison| poison.into_inner());
            queue = waited;
            if timed_out.timed_out() {
                return Found::Quiet;
            }
        }
    }
}

/// Takes the next run: one larger file, or consecutive batch jobs, at most
/// [`RUN_JOBS`].
fn take_run(queue: &mut Queue<Job>) -> Option<Vec<Job>> {
    let first = queue.items.pop_front()?;
    let mut run = vec![first];
    if matches!(run[0], Job::Batch { .. }) {
        while run.len() < RUN_JOBS && matches!(queue.items.front(), Some(Job::Batch { .. })) {
            run.push(queue.items.pop_front().expect("a queued batch job"));
        }
    }
    queue.bytes -= run.iter().map(Job::weight).sum::<usize>();
    Some(run)
}

/// Writes folder `id`'s own metadata once nothing below it is unwritten,
/// then its parent's.
fn settle(
    folders: &mut HashMap<u64, Pending>,
    mut id: u64,
    on_part: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    loop {
        let Some(pending) = folders.get_mut(&id) else {
            return Ok(());
        };
        if pending.jobs != Some(pending.done) || pending.below > 0 {
            return Ok(());
        }
        let Some(meta) = pending.meta.take() else {
            return Ok(());
        };
        let parent = pending.parent;
        on_part(&meta)?;
        folders.remove(&id);
        let Some(parent) = parent else {
            return Ok(());
        };
        folders
            .get_mut(&parent)
            .expect("a folder is closed after the folder it is in")
            .below -= 1;
        id = parent;
    }
}

/// The walk thread's own state: the readers it starts, and the cache its
/// length demands keep.
struct Walking<'s, 'env> {
    pipeline: &'s Pipeline<'s>,
    scope: &'s Scope<'s, 'env>,
    started: usize,
    lengths: ReadCache,
}

impl Intake for Walking<'_, '_> {
    fn folders(&mut self, part: Vec<u8>) -> Result<()> {
        self.pipeline.entries(part, Vec::new())
    }

    fn leaves(&mut self, id: u64, leaves: Vec<Leaf>, reader: &Cached<'_>) -> Result<usize> {
        let jobs = self.pipeline.pinned.jobs(id, leaves, &mut self.lengths)?;
        let count = jobs.len();
        for job in jobs {
            let unqueued = self.pipeline.jobs.offer(job);
            self.start_readers(unqueued.is_some())?;
            // Every reader is started and the queue is full: read it here.
            if let Some(job) = unqueued {
                self.pipeline.read(&[job], reader)?;
            }
        }
        Ok(count)
    }

    fn closed(&mut self, folder: Closed) -> Result<()> {
        self.pipeline.closed(folder)
    }

    fn rest(&mut self, reader: &Cached<'_>) -> Result<()> {
        while let Some(run) = self.pipeline.take_run()? {
            self.pipeline.read(&run, reader)?;
        }
        self.pipeline.jobs.close();
        Ok(())
    }
}

impl Walking<'_, '_> {
    /// Starts a reader while more work is queued than [`WAIT_TO_READ`] whole
    /// files for each one started, or the queue is full: never more readers
    /// than jobs waiting, at most [`READERS`].
    fn start_readers(&mut self, full: bool) -> Result<()> {
        while self.started < READERS.min(self.pipeline.waiting())
            && (full || self.pipeline.queued() > WAIT_TO_READ * (self.started + 1))
        {
            self.pipeline.spawn_reader(self.scope)?;
            self.started += 1;
        }
        Ok(())
    }
}

/// A walk or reader thread: a thread that panicked fails the export, and
/// the last to end closes the tail.
struct Producer<'a>(&'a Pipeline<'a>);

impl Drop for Producer<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0
                .halt(Some(refused("Failed", "an export thread panicked")));
        }
        if self.0.producers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.tail.close();
        }
    }
}

/// The writer's thread while the stream runs: a panic of its ends the walk
/// and the readers as a failure does.
struct Leaving<'a>(&'a Pipeline<'a>);

impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.halt(None);
        }
    }
}

/// A Store port failure as the refusal an object demand's is.
fn demand(error: Arc<PortError>) -> SdkRefusal {
    lookup::content(error.object_demand())
}

fn unavailable(thread: &str, error: &std::io::Error) -> SdkRefusal {
    refused(
        "Unavailable",
        format!("an export {thread} thread did not start ({error})"),
    )
}
