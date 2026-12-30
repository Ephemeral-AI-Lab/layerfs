//! Constructs each host regular-file identity once into the single Save owner.
//!
//! The owning thread alone reads the backing and accepts objects. It feeds a
//! fixed job queue from the backed identity stream; constructors return bounded
//! ordered batches, and each constructed root is recorded against its identity
//! in bounded write windows. Neither queue grows with the acquired root.
//!
//! The owner hands objects to the Save in job order, whatever order the
//! constructors finish in (layerfs-project#284): each constructor answers on
//! a bounded channel of its own, a constructor notes each job it takes while
//! it holds the job queue, and the owner reads the channel of the next job's
//! constructor until that job is done. What a Save sends depends on the order
//! its objects arrive in (the similarity ring proposes the last similar object
//! stored as a delta base), so an Init of the same tree now sends the same
//! statements every time.
use crate::backing::{Backing, Stamp, WINDOW_ROWS};
use crate::error::ProjectError as Failure;
use crate::error::{content, malformed, storage, SourceRefusal};
#[cfg(unix)]
use crate::import::sha1::Sha1;
use crate::{
    batch::{BatchProducer, Event, ImportBatch, QUEUE_SLOTS},
    import::{observe::InitStep, Host},
    namespace::ImportProgress,
};
use layerfs_content::{construct_stream, ObjectId};
use layerfs_storage::port::acquisition::{self, WRITE_WINDOW_ROWS};
use layerfs_storage::{Save, Storage};
use layerfs_telemetry::timer::Timing;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File},
    os::unix::ffi::{OsStrExt, OsStringExt},
};

const INIT_WORKERS: usize = 4;

/// The first path of one host identity with the evidence it must keep matching.
struct Job {
    /// Canonical position, shared by every later path of the identity.
    id: u64,
    path: PathBuf,
    stamp: Stamp,
}
impl Job {
    fn of(job: acquisition::Job) -> Result<Self, Failure> {
        Ok(Self {
            id: job.position,
            stamp: Stamp::from_identity(&job.host),
            path: super::host_path(job.host_path)?,
        })
    }
}

/// Constructs every host identity once and records its root in backing.
///
/// Returns the tree's logical bytes: each constructed identity's length once
/// per path that names it (its first path and every later alias), which is
/// what `statistics::logical_size` sums over the built root (#818 I1).
///
/// On Unix a recognized Git index is counted here but set aside: the tree save
/// constructs it, once every file it names was compared with it.
pub(crate) fn save_files(
    backing: &Backing<'_>,
    aliases: usize,
    store: &Storage,
    save: &Save<'_>,
    host: &Host,
    progress: &mut ImportProgress,
) -> Result<u128, Failure> {
    #[cfg(windows)]
    if aliases != 0 {
        // NTFS admission requires a single link. An alias observed across
        // the walk means the caller did not keep the source stable.
        return Err(Failure::refused(SourceRefusal::Changed, host.path()));
    }
    let policy = store.policy().construction();
    let capacities = policy.capacities();
    let deadline = progress.deadline();
    let stop = progress.stop().map(Arc::clone);
    progress.counters.step(InitStep::Files);
    let counters = Arc::clone(&progress.counters);
    let (feed, jobs) = mpsc::sync_channel::<Job>(WINDOW_ROWS);
    let jobs = Mutex::new(jobs);
    let mut host_files = backing.jobs();
    let mut roots: Vec<(u64, ObjectId)> = Vec::new();
    let logical = std::thread::scope(|workers| -> Result<u128, Failure> {
        let mut feed = Some(feed);
        // The bytes of the indexes set aside.
        #[cfg(unix)]
        let mut aside = 0u128;
        // Each job's constructor, in job order: noted while the job queue is
        // held, so the notes come in the order the jobs were fed.
        let (took, taken) = mpsc::channel::<(u64, usize)>();
        // Per constructor: its output, and the events of a batch read from
        // it that belong to later jobs.
        let mut outputs = Vec::with_capacity(INIT_WORKERS);
        let mut constructors = Vec::with_capacity(INIT_WORKERS);
        for me in 0..INIT_WORKERS {
            let (sender, output) = mpsc::sync_channel::<ImportBatch>(QUEUE_SLOTS / INIT_WORKERS);
            outputs.push((output, VecDeque::<Event>::new()));
            let took = took.clone();
            let jobs = &jobs;
            let counters = &counters;
            let stop = stop.as_deref();
            // admitted before the job queue is read: one the OS refuses
            // ends the run before any constructor starts on a job
            let started = std::thread::Builder::new()
                .name(format!("layerfs-init-file-{me}"))
                .spawn_scoped(workers, move || {
                    // This constructor's logical bytes, merged once at the end.
                    let mut logical = 0u128;
                    let mut producer = BatchProducer::new(&sender);
                    while let Some(job) = next_job(jobs, (&took, me), &mut producer) {
                        let result = construct_file(
                            &job,
                            host,
                            policy,
                            &capacities,
                            &mut producer,
                            deadline,
                            stop,
                        );
                        if result.is_ok() {
                            counters.built(job.stamp.len);
                            logical += u128::from(job.stamp.len);
                        }
                        if producer.done(job.id as usize, result).is_err() {
                            return logical;
                        }
                    }
                    let _ = producer.flush();
                    logical
                });
            match started {
                Ok(constructor) => constructors.push(constructor),
                Err(_) => {
                    // The constructors already started would wait on the job
                    // queue for good: with it and their outputs closed they
                    // end, and the scope joins them before it returns
                    drop(feed.take());
                    drop(outputs);
                    return Err(Failure::WorkerUnavailable);
                }
            }
        }
        drop(took);
        let (mut sent, mut finished) = (0usize, 0usize);
        // The one job the full queue handed back, offered again before the next.
        let mut held: Option<Job> = None;
        // The job whose objects the Save takes now, and its constructor.
        let mut current: Option<(u64, usize)> = None;
        loop {
            progress.tick()?;
            while let Some(sender) = &feed {
                let job = match held.take() {
                    Some(job) => job,
                    None => match host_files.next()? {
                        Some(job) => Job::of(job)?,
                        None => {
                            feed = None;
                            break;
                        }
                    },
                };
                #[cfg(unix)]
                if host.set_aside(&job.path, job.id, job.stamp) {
                    counters.built(job.stamp.len);
                    aside += u128::from(job.stamp.len);
                    continue;
                }
                match sender.try_send(job) {
                    Ok(()) => sent += 1,
                    Err(mpsc::TrySendError::Full(job)) => {
                        held = Some(job);
                        break;
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        return Err(Failure::WorkerUnavailable)
                    }
                }
            }
            if feed.is_none() && finished == sent {
                // Every completion arrived and the job queue is closed, so
                // each constructor ends with nothing left to send.
                drop(outputs);
                #[cfg(unix)]
                let mut logical = aside;
                #[cfg(windows)]
                let mut logical = 0u128;
                for constructor in constructors {
                    logical += constructor.join().map_err(|_| Failure::WorkerUnavailable)?;
                }
                return Ok(logical);
            }
            let (job, constructor) = match current {
                Some(current) => current,
                None => match taken.recv_timeout(Duration::from_millis(500)) {
                    Ok(next) => *current.insert(next),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(Failure::WorkerUnavailable)
                    }
                },
            };
            let (output, events) = &mut outputs[constructor];
            if events.is_empty() {
                match output.recv_timeout(Duration::from_millis(500)) {
                    Ok(batch) => events.extend(batch.events),
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(Failure::WorkerUnavailable)
                    }
                }
            }
            // This job's objects, up to its completion; a constructor's
            // later jobs stay queued behind it.
            while let Some(event) = events.pop_front() {
                match event {
                    Event::Object(object) => save.accept(object).map_err(storage)?,
                    Event::Done(id, result) => {
                        if id as u64 != job {
                            return Err(malformed());
                        }
                        roots.push((job, result?));
                        finished += 1;
                        current = None;
                        if roots.len() == WRITE_WINDOW_ROWS {
                            backing.complete_files(&mut roots)?;
                        }
                        break;
                    }
                }
            }
        }
    })?;
    backing.complete_files(&mut roots)?;
    #[cfg(unix)]
    if aliases > 0 {
        return Ok(logical + check_aliases(backing, progress)?);
    }
    Ok(logical)
}

/// Takes one job and notes it (`took`, with this constructor's index `me`)
/// while the queue is still held, so the owner learns the jobs' constructors
/// in job order. A constructor hands over its pending batch before it waits
/// on the queue or its lock, so the owner always receives the completions
/// that let it refill the queue.
fn next_job(
    jobs: &Mutex<mpsc::Receiver<Job>>,
    (took, me): (&mpsc::Sender<(u64, usize)>, usize),
    producer: &mut BatchProducer<'_>,
) -> Option<Job> {
    if let Ok(queue) = jobs.try_lock() {
        match queue.try_recv() {
            Ok(job) => return took.send((job.id, me)).ok().map(|()| job),
            Err(mpsc::TryRecvError::Disconnected) => return None,
            Err(mpsc::TryRecvError::Empty) => (),
        }
    }
    producer.flush().ok()?;
    let queue = jobs.lock().ok()?;
    let job = queue.recv().ok()?;
    took.send((job.id, me)).ok()?;
    Some(job)
}

/// Every later path of a constructed identity must still name that same file.
///
/// Entries stream in acquisition order, so later paths of one directory share
/// one path read and adjacent later paths of one identity share one evidence read.
/// Returns the later paths' logical bytes: the identity's length once per path.
#[cfg(unix)]
fn check_aliases(backing: &Backing<'_>, progress: &mut ImportProgress) -> Result<u128, Failure> {
    let mut logical = 0u128;
    let mut entries = backing.entries();
    let mut directory: Option<(u64, PathBuf)> = None;
    let mut first: Option<(u64, Stamp)> = None;
    while let Some(entry) = entries.next()? {
        progress.tick()?;
        let Some(canonical) = entry.canonical.filter(|first| *first != entry.position) else {
            continue;
        };
        let parent = entry.key.parent.ok_or_else(malformed)?;
        if directory.as_ref().is_none_or(|(held, _)| *held != parent) {
            let path = OsString::from_vec(backing.directory_path(parent)?);
            directory = Some((parent, PathBuf::from(path)));
        }
        if first.is_none_or(|(held, _)| held != canonical) {
            let job = backing.job(canonical)?;
            first = Some((canonical, Stamp::from_identity(&job.host)));
        }
        let (Some((_, directory)), Some((_, stamp))) = (&directory, &first) else {
            return Err(malformed());
        };
        let path = directory.join(OsStr::from_bytes(&entry.key.name));
        let found = fs::symlink_metadata(&path).map_err(Failure::unreadable(&path))?;
        if !stamp.matches_file(&found) {
            return Err(Failure::refused(SourceRefusal::Changed, path));
        }
        logical += u128::from(stamp.len);
    }
    Ok(logical)
}

struct StopReader<'a, R> {
    inner: R,
    stop: Option<&'a AtomicBool>,
    since_check: usize,
    /// git's digest of the content, when an index asks for it.
    #[cfg(unix)]
    blob: Option<Sha1>,
    /// The last read the host failed; a failed construction does not say
    /// why. One that went on (an interrupted read) leaves this unused.
    failed: Option<std::io::Error>,
}

impl<R: std::io::Read> std::io::Read for StopReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        const CHUNK: usize = 8 << 20;
        let max = buf.len().min(CHUNK);
        let n = self.inner.read(&mut buf[..max]).map_err(|error| {
            let kind = error.kind();
            self.failed = Some(error);
            kind
        })?;
        #[cfg(unix)]
        if let Some(blob) = &mut self.blob {
            blob.update(&buf[..n]);
        }
        self.since_check += n;
        if self.since_check >= CHUNK {
            self.since_check %= CHUNK;
            if self.stop.is_some_and(|s| s.load(Ordering::Acquire)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "stopped",
                ));
            }
        }
        Ok(n)
    }
}

fn construct_file(
    job: &Job,
    host: &Host,
    policy: layerfs_content::ConstructionPolicy,
    capacities: &layerfs_content::ConstructionCapacities,
    producer: &mut BatchProducer<'_>,
    deadline: Instant,
    stop: Option<&AtomicBool>,
) -> Result<ObjectId, Failure> {
    if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
        return Err(Failure::History(layerfs_history::HistoryError::Stopped));
    }
    if Instant::now() >= deadline {
        return Err(Failure::Deadline);
    }
    let unreadable = || Failure::unreadable(&job.path);
    #[cfg(windows)]
    let (file, _parents) = host.file(&job.path, job.stamp)?;
    #[cfg(unix)]
    let (file, tracked, blob) = {
        let file = File::open(&job.path).map_err(unreadable())?;
        let metadata = file.metadata().map_err(unreadable())?;
        if !job.stamp.matches_file(&metadata) {
            return Err(Failure::refused(SourceRefusal::Changed, &job.path));
        }
        let tracked = host.find(&job.path)?;
        let blob = tracked
            .as_ref()
            .filter(|entry| !entry.unchanged(&metadata))
            .map(|_| Sha1::blob(job.stamp.len));
        (file, tracked, blob)
    };
    let mut reader = StopReader {
        inner: file,
        stop,
        since_check: 0,
        #[cfg(unix)]
        blob,
        failed: None,
    };
    let (result, _) = Timing::disabled("history.import_file", |scope| {
        construct_stream(
            policy,
            capacities,
            &mut reader,
            producer,
            scope.child("content.construct"),
        )
    });
    let StopReader {
        inner: file,
        #[cfg(unix)]
        blob,
        failed,
        ..
    } = reader;
    if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
        return Err(Failure::History(layerfs_history::HistoryError::Stopped));
    }
    let built = result.map_err(|error| match failed {
        Some(read) => unreadable()(read),
        None => content(error),
    })?;
    #[cfg(unix)]
    let unchanged = || -> Result<bool, Failure> {
        Ok(job
            .stamp
            .matches_file(&file.metadata().map_err(unreadable())?)
            && job
                .stamp
                .matches_file(&fs::symlink_metadata(&job.path).map_err(unreadable())?))
    };
    #[cfg(windows)]
    let unchanged = || host.unchanged(&file, &job.path, job.stamp);
    if built.logical_len != job.stamp.len || !unchanged()? {
        return Err(Failure::refused(SourceRefusal::Changed, &job.path));
    }
    if Instant::now() >= deadline {
        return Err(Failure::Deadline);
    }
    #[cfg(unix)]
    if let Some(entry) = tracked {
        if blob.is_none_or(|content| entry.names(content)) {
            entry.fill(job.id, &job.stamp)?;
        }
    }
    Ok(built.root)
}
