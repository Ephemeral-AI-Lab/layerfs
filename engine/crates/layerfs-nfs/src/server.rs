//! One export on one loopback TCP listener: MOUNT and NFS on the same port.
//!
//! `READ` calls (and pipelined `READDIR`/`READDIRPLUS` calls) run on a lazy
//! bounded worker pool; `READ` calls for the same filehandle are serialized
//! in FIFO order (continued in-place on the same worker) while distinct
//! filehandles run in parallel across the pool. Lightweight metadata reads
//! run inline on the connection thread without draining workers, and mutating
//! calls drain in-flight workers and release publication tickets only after
//! the reply is sent.
use crate::{
    kernel::{mutation::Tickets, Kernel, Released},
    procedures::{
        mount,
        program::{self, Policy},
    },
    protocol::{
        handle::HANDLE_BYTES,
        rpc::{self, Accept, Refused},
        xdr,
    },
};
use layerfs_overlay::KernelMount;
use layerfs_vfs::ports::mount::MountServices;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// What the export shows and allows.
#[derive(Clone, Debug)]
pub struct ExportConfig {
    /// The path MNT accepts, normally "/".
    pub path: String,
    /// The identity every inode is shown as.
    pub uid: u32,
    pub gid: u32,
    /// Changing procedures answer `NFS3ERR_ROFS`.
    pub read_only: bool,
    /// Keep macOS AppleDouble `._*` names out of the Workspace: a regular
    /// file lives in the export's memory, any other kind is refused (see
    /// [`crate::apple_double`]).
    pub refuse_apple_double: bool,
    /// Lookup references kept before the least recently used are collected
    /// (see [`crate::kernel`]); [`crate::kernel::LOOKUPS_HELD`] by default.
    pub lookups_held: usize,
    /// Listed names kept before the first pruning of those no open
    /// descriptor published (see [`crate::kernel::Kernel::continuing`]);
    /// [`crate::kernel::COOKIES_HELD`] by default.
    pub cookies_held: usize,
    /// Scratch directory where AppleDouble companion bodies spill when resident
    /// bytes exceed [`Self::companion_resident_bytes`]. Removed when set and
    /// when the export releases.
    pub companion_spill_dir: Option<std::path::PathBuf>,
    /// Resident memory budget for AppleDouble companion bodies before spilling
    /// to [`Self::companion_spill_dir`]; [`crate::apple_double::companions::RESIDENT_BYTES`]
    /// by default.
    pub companion_resident_bytes: usize,
    /// Maximum AppleDouble companion index entries held at once;
    /// [`crate::apple_double::companions::HELD`] by default.
    pub companions_held: usize,
}
impl ExportConfig {
    /// A writable export of "/" shown as `uid`:`gid`, refusing AppleDouble
    /// names, with the default reference bound.
    pub fn writable(uid: u32, gid: u32) -> Self {
        Self {
            path: "/".into(),
            uid,
            gid,
            read_only: false,
            refuse_apple_double: true,
            lookups_held: crate::kernel::LOOKUPS_HELD,
            cookies_held: crate::kernel::COOKIES_HELD,
            companion_spill_dir: None,
            companion_resident_bytes: crate::apple_double::companions::RESIDENT_BYTES,
            companions_held: crate::apple_double::companions::HELD,
        }
    }
}

/// Calls served and time spent, per procedure.
pub struct Counters {
    nfs: [(AtomicU64, AtomicU64); 22],
    mount: [(AtomicU64, AtomicU64); 6],
}
impl Default for Counters {
    fn default() -> Self {
        Self {
            nfs: std::array::from_fn(|_| Default::default()),
            mount: std::array::from_fn(|_| Default::default()),
        }
    }
}
/// One procedure's totals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Count {
    pub procedure: &'static str,
    pub calls: u64,
    pub nanoseconds: u64,
}
const MOUNT_PROCEDURES: [&str; 6] = ["MNT_NULL", "MNT", "DUMP", "UMNT", "UMNTALL", "EXPORT"];
impl Counters {
    fn charge(&self, program: u32, procedure: u32, started: Instant) {
        let slot = match program {
            program::PROGRAM => self.nfs.get(procedure as usize),
            mount::PROGRAM => self.mount.get(procedure as usize),
            _ => None,
        };
        if let Some((calls, time)) = slot {
            calls.fetch_add(1, Ordering::Relaxed);
            let spent = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            time.fetch_add(spent, Ordering::Relaxed);
        }
    }
    /// Procedures called at least once.
    pub fn snapshot(&self) -> Vec<Count> {
        let rows = |names: &[&'static str], slots: &[(AtomicU64, AtomicU64)]| {
            names
                .iter()
                .zip(slots)
                .map(|(name, (calls, time))| Count {
                    procedure: name,
                    calls: calls.load(Ordering::Relaxed),
                    nanoseconds: time.load(Ordering::Relaxed),
                })
                .filter(|count| count.calls > 0)
                .collect::<Vec<_>>()
        };
        let mut all = rows(&MOUNT_PROCEDURES, &self.mount);
        all.extend(rows(&program::PROCEDURES, &self.nfs));
        all
    }
}

/// Marks a refresh chmod on the export it came from (see [`crate::kernel::refresh`]);
/// holds no reference that keeps a stopped export alive.
#[derive(Clone)]
pub struct Refresher(std::sync::Weak<Shared>);
impl Refresher {
    /// Marks `serial` for the refresh chmod to `mode` about to be sent;
    /// false once the export is gone or stopping, when no chmod is due.
    pub fn arm(&self, serial: u64, mode: u32) -> bool {
        let Some(shared) = self.0.upgrade() else {
            return false;
        };
        if shared.stopping.load(Ordering::Acquire) {
            return false;
        }
        shared.kernel.arm_refresh(serial, mode);
        true
    }
    /// The `fileid` the client shows for `serial`, to tell whether a path
    /// still names it (see
    /// [`Identity::fileid`](crate::protocol::attributes::Identity::fileid));
    /// `None` once the export is gone, or for a serial with none.
    pub fn fileid(&self, serial: u64) -> Option<u64> {
        let shared = self.0.upgrade()?;
        let identity = shared.kernel.identity();
        identity.fileid(serial).ok()
    }
}

type FhKey = [u8; HANDLE_BYTES];

struct Job {
    shared: Arc<Shared>,
    record: Vec<u8>,
    fh: Option<FhKey>,
    writer: Arc<Mutex<TcpStream>>,
    write_err: Arc<AtomicBool>,
    inflight: InflightGuard,
}

struct QueueState {
    ready: VecDeque<Job>,
    busy_fh: HashSet<FhKey>,
    deferred: HashMap<FhKey, VecDeque<Job>>,
    closed: bool,
}

struct JobQueue {
    state: Mutex<QueueState>,
    cv: Condvar,
}
impl JobQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                ready: VecDeque::new(),
                busy_fh: HashSet::new(),
                deferred: HashMap::new(),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }
    fn push(&self, job: Job) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(fh) = job.fh {
            if state.busy_fh.contains(&fh) {
                state.deferred.entry(fh).or_default().push_back(job);
                return;
            }
            state.busy_fh.insert(fh);
        }
        state.ready.push_back(job);
        self.cv.notify_one();
    }
    fn pop(&self) -> Option<Job> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        loop {
            if let Some(job) = state.ready.pop_front() {
                return Some(job);
            }
            if state.closed && state.busy_fh.is_empty() {
                return None;
            }
            state = self
                .cv
                .wait(state)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }
    fn advance_lane(&self, fh: &FhKey, must_yield: bool, yield_if_ready: bool) -> Option<Job> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(queue) = state.deferred.get_mut(fh) {
            if let Some(next) = queue.pop_front() {
                if queue.is_empty() {
                    state.deferred.remove(fh);
                }
                if must_yield || (yield_if_ready && !state.ready.is_empty()) {
                    state.ready.push_back(next);
                    self.cv.notify_one();
                    return None;
                }
                return Some(next);
            }
            state.deferred.remove(fh);
        }
        state.busy_fh.remove(fh);
        if state.closed && state.busy_fh.is_empty() {
            self.cv.notify_all();
        }
        None
    }
    fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        state.closed = true;
        self.cv.notify_all();
    }
}

struct FhLaneGuard<'a> {
    queue: &'a JobQueue,
    fh: Option<FhKey>,
}
impl<'a> FhLaneGuard<'a> {
    fn new(queue: &'a JobQueue, fh: FhKey) -> Self {
        Self {
            queue,
            fh: Some(fh),
        }
    }
    fn take_next(&mut self, yield_if_ready: bool) -> Option<Job> {
        let fh = self.fh?;
        match self.queue.advance_lane(&fh, false, yield_if_ready) {
            Some(next) => Some(next),
            None => {
                self.fh = None;
                None
            }
        }
    }
}
impl Drop for FhLaneGuard<'_> {
    fn drop(&mut self) {
        if let Some(fh) = self.fh.take() {
            let _ = self.queue.advance_lane(&fh, true, false);
        }
    }
}

struct WorkerPool {
    queue: Arc<JobQueue>,
    started: AtomicBool,
    threads: Mutex<(Vec<JoinHandle<()>>, bool)>,
}
impl WorkerPool {
    fn new() -> Self {
        Self {
            queue: Arc::new(JobQueue::new()),
            started: AtomicBool::new(false),
            threads: Mutex::new((Vec::new(), false)),
        }
    }
    fn ensure_started(&self) -> bool {
        if self.started.load(Ordering::Acquire) {
            return true;
        }
        let mut state = self
            .threads
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.1 {
            return false;
        }
        if !state.0.is_empty() {
            return true;
        }
        let count = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(4, 8);
        for index in 0..count {
            let queue = self.queue.clone();
            if let Ok(handle) = thread::Builder::new()
                .name(format!("layerfs-nfs-worker-{index}"))
                .spawn(move || worker_loop(queue))
            {
                state.0.push(handle);
            }
        }
        if !state.0.is_empty() {
            self.started.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }
    fn submit(&self, job: Job) -> Result<(), Job> {
        if !self.ensure_started() {
            return Err(job);
        }
        self.queue.push(job);
        Ok(())
    }
    fn shutdown(&self) {
        self.queue.close();
        let threads = {
            let mut state = self
                .threads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            state.1 = true;
            self.started.store(false, Ordering::Release);
            std::mem::take(&mut state.0)
        };
        for handle in threads {
            drop(handle.join());
        }
    }
}

struct Inflight {
    count: AtomicUsize,
    lock: Mutex<()>,
    cv: Condvar,
}
impl Inflight {
    fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
            lock: Mutex::new(()),
            cv: Condvar::new(),
        }
    }
    fn active(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }
    fn acquire(self: &Arc<Self>) -> InflightGuard {
        // Only the owning connection thread increments `count`.
        if self.count.load(Ordering::Acquire) < MAX_INFLIGHT {
            self.count.fetch_add(1, Ordering::AcqRel);
            return InflightGuard(self.clone());
        }
        let mut guard = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        while self.count.load(Ordering::Acquire) >= MAX_INFLIGHT {
            guard = self
                .cv
                .wait(guard)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        self.count.fetch_add(1, Ordering::AcqRel);
        drop(guard);
        InflightGuard(self.clone())
    }
    fn drain(&self) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        let mut guard = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        while self.count.load(Ordering::Acquire) > 0 {
            guard = self
                .cv
                .wait(guard)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }
}

struct InflightGuard(Arc<Inflight>);
impl Drop for InflightGuard {
    fn drop(&mut self) {
        let prev = self.0.count.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 || prev == MAX_INFLIGHT {
            let _guard = self
                .0
                .lock
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            self.0.cv.notify_all();
        }
    }
}

struct TicketGuard<'a> {
    tickets: Tickets,
    shared: &'a Shared,
}
impl Drop for TicketGuard<'_> {
    fn drop(&mut self) {
        std::mem::take(&mut self.tickets).replied(&self.shared.kernel);
    }
}

struct DrainGuard<'a>(&'a Inflight);
impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        self.0.drain();
    }
}

fn run_job(job: Job) {
    // Keep `_inflight` outermost so it drops after reply write, `write_err`, and `TicketGuard`.
    let _inflight = job.inflight;
    let shared = job.shared;
    let record = job.record;
    let writer = job.writer;
    let write_err = job.write_err;
    let mut guard = TicketGuard {
        tickets: Tickets::default(),
        shared: &shared,
    };
    if !shared.stopping.load(Ordering::Acquire) && !write_err.load(Ordering::Acquire) {
        if let Some(reply) = answer_guarded(&shared, &record, &mut guard.tickets) {
            let mut stream = writer.lock().unwrap_or_else(|poison| poison.into_inner());
            if !write_err.load(Ordering::Acquire)
                && rpc::write_record(&mut *stream, &reply).is_err()
            {
                let _ = stream.shutdown(Shutdown::Both);
                write_err.store(true, Ordering::Release);
            }
        }
    }
    drop(guard);
}

fn worker_loop(queue: Arc<JobQueue>) {
    while let Some(mut job) = queue.pop() {
        let mut lane = job.fh.map(|fh| FhLaneGuard::new(&queue, fh));
        let mut streak = 0usize;
        loop {
            run_job(job);
            streak += 1;
            let Some(next) = lane
                .as_mut()
                .and_then(|guard| guard.take_next(streak >= LANE_YIELD_AFTER))
            else {
                break;
            };
            job = next;
        }
    }
}

const MAX_INFLIGHT: usize = 32;
const LANE_YIELD_AFTER: usize = MAX_INFLIGHT;
const MAX_CONNECTIONS: usize = 32;
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

struct Shared {
    kernel: Kernel,
    /// The WRITE/COMMIT verifier: fresh for every export.
    verifier: [u8; 8],
    config: ExportConfig,
    counters: Counters,
    workers: WorkerPool,
    stopping: AtomicBool,
    exited: AtomicBool,
    joined: AtomicBool,
    connections: Mutex<Vec<(TcpStream, JoinHandle<()>)>>,
}
/// A running export.
pub struct Server {
    address: SocketAddr,
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}
impl Server {
    /// Serves the engine mount `mount` over `services` on `listener`.
    pub fn start(
        listener: TcpListener,
        services: Arc<dyn MountServices>,
        mount: KernelMount,
        config: ExportConfig,
    ) -> io::Result<Self> {
        let address = listener.local_addr()?;
        let kernel = Kernel::new(services, mount, config.uid, config.gid)
            .refusing_apple_double(config.refuse_apple_double)
            .holding(config.lookups_held)
            .holding_cookies(config.cookies_held);
        kernel.configure_companions(
            config.companion_spill_dir.clone(),
            config.companion_resident_bytes,
            config.companions_held,
        );
        let shared = Arc::new(Shared {
            kernel,
            verifier: fresh_verifier(),
            config,
            counters: Counters::default(),
            workers: WorkerPool::new(),
            stopping: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            joined: AtomicBool::new(false),
            connections: Mutex::default(),
        });
        let accepting = shared.clone();
        let accept = thread::Builder::new()
            .name("layerfs-nfs-accept".into())
            .spawn(move || accept_loop(&listener, &accepting))?;
        Ok(Self {
            address,
            shared,
            accept: Some(accept),
        })
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }
    pub fn counters(&self) -> Vec<Count> {
        self.shared.counters.snapshot()
    }
    /// The synthetic kernel's current holdings.
    pub fn held(&self) -> Released {
        self.shared.kernel.held()
    }
    /// Closes the implicit file descriptors no silly name needs, for example
    /// before a Commit; the next READ or WRITE reopens one. Returns how many.
    pub fn close_files(&self) -> Result<usize, crate::kernel::FileCloseFailure> {
        self.shared.kernel.close_files()
    }
    /// After a Commit installed a root other than the one the client saw:
    /// closes the implicit file and enumeration descriptors, so the next
    /// READ reopens the installed file and a continuing READDIR restarts.
    /// Attributes the client cached are revalidated on its own schedule
    /// (`actimeo`, close-to-open). Returns (files, directories) closed.
    pub fn installed(&self) -> Result<(usize, usize), crate::kernel::FileCloseFailure> {
        self.shared.kernel.clear_clean_apple_double_dirs();
        let directories = self.shared.kernel.close_directories();
        self.shared
            .kernel
            .close_files()
            .map(|files| (files, directories))
    }
    /// After an install: the paths below the mount point of the stale
    /// `serials` the client may cache, each with its serial, for the
    /// mode-preserving SETATTR that makes the client drop its cache (see
    /// [`crate::kernel::refresh`]). Marks nothing: [`Refresher::arm`] does, per path.
    pub fn refresh(
        &self,
        serials: impl IntoIterator<Item = u64>,
    ) -> Vec<(u64, std::path::PathBuf)> {
        use std::os::unix::ffi::OsStrExt;
        (self.shared.kernel.refresh(serials).into_iter())
            .map(|(serial, names)| {
                let path = (names.iter())
                    .map(|name| std::ffi::OsStr::from_bytes(name))
                    .collect();
                (serial, path)
            })
            .collect()
    }
    /// A handle that marks refresh chmods without keeping the export alive.
    pub fn refresher(&self) -> Refresher {
        Refresher(Arc::downgrade(&self.shared))
    }
    /// The write verifier this export answers WRITE and COMMIT with.
    pub fn verifier(&self) -> [u8; 8] {
        self.shared.verifier
    }
    pub fn exited(&self) -> bool {
        self.shared.exited.load(Ordering::Acquire)
    }
    pub fn joined(&self) -> bool {
        self.shared.joined.load(Ordering::Acquire)
    }
    /// Stops accepting, closes every connection, joins every thread, then
    /// releases the synthetic kernel's descriptors and references. The engine
    /// mount itself stays with the caller, who revokes it afterwards.
    pub fn stop(mut self) -> Released {
        self.shutdown()
    }
    pub fn shutdown(&mut self) -> Released {
        let Some(accept) = self.accept.take() else {
            return Released::default();
        };
        self.shared.stopping.store(true, Ordering::Release);
        // Wake the blocking accept; it sees the flag and returns.
        drop(TcpStream::connect(self.address));
        drop(accept.join());
        self.shared.exited.store(true, Ordering::Release);
        let connections = std::mem::take(
            &mut *self
                .shared
                .connections
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        for (stream, _) in &connections {
            drop(stream.shutdown(Shutdown::Both));
        }
        for (_, thread) in connections {
            drop(thread.join());
        }
        self.shared.workers.shutdown();
        self.shared.joined.store(true, Ordering::Release);
        self.shared.kernel.release()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}
fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.stopping.load(Ordering::Acquire) {
            shared.exited.store(true, Ordering::Release);
            return;
        }
        let stream = match stream {
            Ok(stream) => stream,
            Err(_) => {
                thread::sleep(ACCEPT_ERROR_BACKOFF);
                if shared.stopping.load(Ordering::Acquire) {
                    shared.exited.store(true, Ordering::Release);
                    return;
                }
                continue;
            }
        };
        {
            let mut connections = shared
                .connections
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            connections.retain(|(_, thread)| !thread.is_finished());
            if connections.len() >= MAX_CONNECTIONS {
                continue;
            }
        }
        drop(stream.set_nodelay(true));
        let Ok(control) = stream.try_clone() else {
            continue;
        };
        let serving = shared.clone();
        let spawned = thread::Builder::new()
            .name("layerfs-nfs-connection".into())
            .spawn(move || connection(stream, serving));
        if let Ok(thread) = spawned {
            let mut connections = shared
                .connections
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            connections.push((control, thread));
        }
    }
}
fn peek_read_fh(record: &[u8]) -> Option<FhKey> {
    let mut reader = xdr::Reader::new(record.get(24..)?);
    let _cred_flavor = reader.u32().ok()?;
    let _cred_body = reader.opaque(400).ok()?;
    let _verf_flavor = reader.u32().ok()?;
    let _verf_body = reader.opaque(400).ok()?;
    let fh = reader.opaque(64).ok()?;
    fh.try_into().ok()
}

fn is_read_only_nfs(record: &[u8]) -> Option<u32> {
    match rpc::peek_call_key(record) {
        Some((
            program::PROGRAM,
            program::VERSION,
            proc @ (0 | 1 | 3 | 4 | 5 | 6 | 16 | 17 | 18 | 19 | 20),
        )) => Some(proc),
        _ => None,
    }
}

fn connection(mut stream: TcpStream, shared: Arc<Shared>) {
    let writer = stream.try_clone().ok().map(|s| Arc::new(Mutex::new(s)));
    let inflight = Arc::new(Inflight::new());
    let _drain = DrainGuard(&inflight);
    let write_err = Arc::new(AtomicBool::new(false));
    let mut records = rpc::Records::new();
    loop {
        if write_err.load(Ordering::Acquire) {
            break;
        }
        let Ok(Some(record)) = records.read(&mut stream) else {
            break;
        };
        if shared.stopping.load(Ordering::Acquire) || write_err.load(Ordering::Acquire) {
            break;
        }
        let read_only = is_read_only_nfs(&record);
        if let (Some(proc), Some(writer)) = (read_only, writer.as_ref()) {
            let dispatch = proc == 6
                || (matches!(proc, 16 | 17) && (records.has_buffered() || inflight.active() > 0));
            if dispatch {
                let fh = if proc == 6 {
                    peek_read_fh(&record)
                } else {
                    None
                };
                let ticket = inflight.acquire();
                if let Err(job) = shared.workers.submit(Job {
                    shared: shared.clone(),
                    record,
                    fh,
                    writer: writer.clone(),
                    write_err: write_err.clone(),
                    inflight: ticket,
                }) {
                    run_job(job);
                }
                continue;
            }
        } else if read_only.is_none() {
            inflight.drain();
            if shared.stopping.load(Ordering::Acquire) || write_err.load(Ordering::Acquire) {
                break;
            }
        }
        let mut guard = TicketGuard {
            tickets: Tickets::default(),
            shared: &shared,
        };
        let Some(reply) = answer_guarded(&shared, &record, &mut guard.tickets) else {
            continue;
        };
        // The single reply attempt, then the release of every ticket it
        // owed, whether or not the reply reached the client.
        let sent = if inflight.active() == 0 {
            if write_err.load(Ordering::Acquire) {
                drop(guard);
                break;
            }
            rpc::write_record(&mut stream, &reply)
        } else if let Some(writer) = writer.as_ref() {
            let mut out = writer.lock().unwrap_or_else(|poison| poison.into_inner());
            if write_err.load(Ordering::Acquire) {
                drop(out);
                drop(guard);
                break;
            }
            let sent = rpc::write_record(&mut *out, &reply);
            if sent.is_err() {
                let _ = out.shutdown(Shutdown::Both);
                write_err.store(true, Ordering::Release);
            }
            sent
        } else {
            rpc::write_record(&mut stream, &reply)
        };
        drop(guard);
        if sent.is_err() {
            break;
        }
    }
    drop(_drain);
}
/// A verifier no earlier export of this process or machine is likely to
/// have used: the clock and the process, under a per-process random key.
fn fresh_verifier() -> [u8; 8] {
    use std::hash::BuildHasher;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    std::collections::hash_map::RandomState::new()
        .hash_one((now, std::process::id()))
        .to_be_bytes()
}
/// Runs [`answer`] behind `catch_unwind` so a panicking handler cannot kill a
/// worker thread, leak `inflight`/publication tickets, or leave the NFS client
/// waiting for a reply: replies `Accept::SystemErr` for that call's XID.
fn answer_guarded(shared: &Shared, record: &[u8], tickets: &mut Tickets) -> Option<Vec<u8>> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        answer(shared, record, tickets)
    })) {
        Ok(reply) => reply,
        Err(_) => {
            rpc::peek_xid(record).map(|xid| rpc::accepted(xid, Accept::SystemErr).into_bytes())
        }
    }
}
/// The reply to one record, or none when the record is not a call.
/// Mutations the call decided go to `tickets`.
fn answer(shared: &Shared, record: &[u8], tickets: &mut Tickets) -> Option<Vec<u8>> {
    let started = Instant::now();
    let (call, mut arguments) = match rpc::parse_call(record) {
        Ok(parsed) => parsed,
        Err(Refused::Reply(reply)) => return Some(reply),
        Err(Refused::Undecodable) => return None,
    };
    let mut out = rpc::accepted(call.xid, Accept::Success);
    let result = match (call.program, call.version) {
        (program::PROGRAM, program::VERSION) => program::call(
            &shared.kernel,
            Policy {
                read_only: shared.config.read_only,
            },
            call.procedure,
            &call.credentials,
            &mut arguments,
            &mut out,
            tickets,
            shared.verifier,
        ),
        (mount::PROGRAM, mount::VERSION) => mount::call(
            &shared.kernel,
            &shared.config.path,
            call.procedure,
            &mut arguments,
            &mut out,
        ),
        (program::PROGRAM, _) => Err(Accept::ProgramMismatch { low: 3, high: 3 }),
        (mount::PROGRAM, _) => Err(Accept::ProgramMismatch { low: 3, high: 3 }),
        _ => Err(Accept::ProgramUnavailable),
    };
    let reply = match result {
        Ok(()) => out.into_bytes(),
        Err(status) => rpc::accepted(call.xid, status).into_bytes(),
    };
    shared
        .counters
        .charge(call.program, call.procedure, started);
    Some(reply)
}
