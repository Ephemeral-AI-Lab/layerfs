//! One export on one loopback TCP listener: MOUNT and NFS on the same port.
//!
//! Read-only calls may run concurrently on a bounded worker pool; mutating calls
//! drain in-flight reads and release publication tickets only after the reply is sent.
use crate::{
    kernel::{mutation::Tickets, Kernel, Released},
    procedures::{
        mount,
        program::{self, Policy},
    },
    protocol::rpc::{self, Accept, Refused},
};
use layerfs_overlay::KernelMount;
use layerfs_vfs::ports::mount::MountServices;
use std::{
    collections::VecDeque,
    io,
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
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
    /// Added to every serial shown as a `fileid` (0 by default), so this
    /// export shows the inode numbers another presentation of the same
    /// tree uses.
    pub fileid_offset: u64,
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
            fileid_offset: 0,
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

struct Job {
    shared: Arc<Shared>,
    record: Vec<u8>,
    writer: Arc<Mutex<TcpStream>>,
    write_err: Arc<AtomicBool>,
    inflight: Arc<(Mutex<usize>, Condvar)>,
}

struct JobQueue {
    state: Mutex<(VecDeque<Job>, bool)>,
    cv: Condvar,
}
impl JobQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new((VecDeque::new(), false)),
            cv: Condvar::new(),
        }
    }
    fn push(&self, job: Job) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.0.push_back(job);
        self.cv.notify_one();
    }
    fn pop(&self) -> Option<Job> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        loop {
            if let Some(job) = guard.0.pop_front() {
                return Some(job);
            }
            if guard.1 {
                return None;
            }
            guard = self
                .cv
                .wait(guard)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }
    fn close(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        guard.1 = true;
        self.cv.notify_all();
    }
}

struct WorkerPool {
    queue: Arc<JobQueue>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}
impl WorkerPool {
    fn new() -> Self {
        Self {
            queue: Arc::new(JobQueue::new()),
            threads: Mutex::new(Vec::new()),
        }
    }
    fn ensure_started(&self, profile_phases: Option<Arc<layerfs_vfs::requests::phase::Phases>>) {
        let mut threads = self
            .threads
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !threads.is_empty() {
            return;
        }
        let count = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(4, 8);
        for index in 0..count {
            let queue = self.queue.clone();
            let phases = profile_phases.clone();
            if let Ok(handle) = thread::Builder::new()
                .name(format!("layerfs-nfs-worker-{index}"))
                .spawn(move || worker_loop(queue, phases))
            {
                threads.push(handle);
            }
        }
    }
    fn submit(&self, job: Job) {
        let phases = crate::profile::enabled().then(|| job.shared.profile.phases.clone());
        self.ensure_started(phases);
        self.queue.push(job);
    }
    fn shutdown(&self) {
        self.queue.close();
        let threads = std::mem::take(
            &mut *self
                .threads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        for handle in threads {
            drop(handle.join());
        }
    }
}

struct InflightGuard<'a>(&'a (Mutex<usize>, Condvar));
impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        let (lock, cv) = self.0;
        let mut count = lock.lock().unwrap_or_else(|poison| poison.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 || *count == MAX_INFLIGHT - 1 {
            cv.notify_all();
        }
    }
}

struct TicketGuard<'a> {
    tickets: Tickets,
    shared: &'a Shared,
}
impl Drop for TicketGuard<'_> {
    fn drop(&mut self) {
        let t_start = Instant::now();
        let t_len = self.tickets.len();
        let tickets = std::mem::take(&mut self.tickets);
        tickets.replied(&self.shared.kernel);
        self.shared.profile.add_tickets(t_start, t_len);
    }
}

struct DrainGuard<'a>(&'a (Mutex<usize>, Condvar));
impl Drop for DrainGuard<'_> {
    fn drop(&mut self) {
        drain_inflight(self.0);
    }
}

fn worker_loop(queue: Arc<JobQueue>, phases: Option<Arc<layerfs_vfs::requests::phase::Phases>>) {
    let prev = phases.map(layerfs_vfs::requests::phase::enter);
    while let Some(job) = queue.pop() {
        let _inflight = InflightGuard(&job.inflight);
        let mut guard = TicketGuard {
            tickets: Tickets::default(),
            shared: &job.shared,
        };
        if !job.shared.stopping.load(Ordering::Acquire) && !job.write_err.load(Ordering::Acquire) {
            if let Some(reply) = answer_guarded(&job.shared, &job.record, &mut guard.tickets) {
                let sent = {
                    let mut stream = job
                        .writer
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    let write_start = Instant::now();
                    let sent = rpc::write_record(&mut *stream, &reply);
                    job.shared.profile.add_write(write_start, reply.len());
                    if sent.is_err() {
                        let _ = stream.shutdown(Shutdown::Both);
                    }
                    sent
                };
                if sent.is_err() {
                    job.write_err.store(true, Ordering::Release);
                }
            }
        }
        drop(guard);
    }
    if let Some(prev) = prev {
        layerfs_vfs::requests::phase::restore(prev);
    }
}

const MAX_INFLIGHT: usize = 32;
const MAX_CONNECTIONS: usize = 32;
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

struct Shared {
    kernel: Kernel,
    /// The WRITE/COMMIT verifier: fresh for every export.
    verifier: [u8; 8],
    config: ExportConfig,
    counters: Counters,
    profile: crate::profile::Profile,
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
            .showing_fileids_from(config.fileid_offset)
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
            profile: crate::profile::Profile::default(),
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
    pub fn profile_report(&self) -> Option<String> {
        crate::profile::enabled().then(|| self.shared.profile.format(&self.counters()))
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
        self.shared.kernel.clear_mkdir_clean_dirs();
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
            // A closed connection's thread has ended; forget it.
            connections.retain(|(_, thread)| !thread.is_finished());
            connections.push((control, thread));
        }
    }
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

fn drain_inflight(inflight: &(Mutex<usize>, Condvar)) {
    let mut count = inflight
        .0
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    while *count > 0 {
        count = inflight
            .1
            .wait(count)
            .unwrap_or_else(|poison| poison.into_inner());
    }
}

fn connection(mut stream: TcpStream, shared: Arc<Shared>) {
    shared.profile.connection_open();
    let prev_phases = crate::profile::enabled()
        .then(|| layerfs_vfs::requests::phase::enter(shared.profile.phases.clone()));
    let writer = stream.try_clone().ok().map(|s| Arc::new(Mutex::new(s)));
    let inflight = Arc::new((Mutex::new(0usize), Condvar::new()));
    let _drain = DrainGuard(&inflight);
    let write_err = Arc::new(AtomicBool::new(false));
    let mut parallel_window: u8 = 0;
    let mut records = rpc::Records::new();
    loop {
        if write_err.load(Ordering::Acquire) {
            break;
        }
        let read_start = Instant::now();
        let record = match records.read(&mut stream) {
            Ok(Some(record)) => {
                shared.profile.add_read(read_start, record.len());
                record
            }
            _ => break,
        };
        if shared.stopping.load(Ordering::Acquire) || write_err.load(Ordering::Acquire) {
            break;
        }
        if let (Some(proc), Some(writer)) = (is_read_only_nfs(&record), writer.as_ref()) {
            let buffered = records.has_buffered();
            let active = {
                *inflight
                    .0
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
            };
            let dispatch =
                matches!(proc, 6 | 16 | 17) || buffered || active > 0 || parallel_window > 0;
            if buffered || active > 0 {
                parallel_window = 16;
            } else {
                parallel_window = parallel_window.saturating_sub(1);
            }
            if dispatch {
                {
                    let mut count = inflight
                        .0
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner());
                    while *count >= MAX_INFLIGHT {
                        count = inflight
                            .1
                            .wait(count)
                            .unwrap_or_else(|poison| poison.into_inner());
                    }
                    *count += 1;
                }
                shared.workers.submit(Job {
                    shared: shared.clone(),
                    record,
                    writer: writer.clone(),
                    write_err: write_err.clone(),
                    inflight: inflight.clone(),
                });
                continue;
            }
        } else {
            drain_inflight(&inflight);
            parallel_window = 0;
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
        let write_start = Instant::now();
        let sent = rpc::write_record(&mut stream, &reply);
        shared.profile.add_write(write_start, reply.len());
        drop(guard);
        if sent.is_err() {
            break;
        }
    }
    drop(_drain);
    if let Some(prev) = prev_phases {
        layerfs_vfs::requests::phase::restore(prev);
    }
    shared.profile.connection_close();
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
    shared.profile.add_parse(started);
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
    shared
        .profile
        .record_proc(call.program, call.procedure, started);
    Some(reply)
}
