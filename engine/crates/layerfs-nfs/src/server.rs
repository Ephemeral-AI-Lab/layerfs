//! One export on one loopback TCP listener: MOUNT and NFS on the same port.
//!
//! Each accepted connection is served by its own thread, one call at a time,
//! in arrival order. A call's reply is written first; only after that single
//! send attempt returned are the publication tickets of the mutations it
//! decided released (see [`crate::kernel::mutation::Tickets`]). A call that
//! panics stays inside its connection thread: its reply is still attempted,
//! with the call's own failure shape, and the export is fenced, so no later
//! call reaches the kernel.
//!
//! Stop ends the accept loop and every connection and waits for their threads
//! up to [`ExportConfig::drain_wait`]. The synthetic kernel's holdings are
//! given back only once no thread is left, so no call is running when
//! references are released; a thread still serving a call keeps them until it
//! leaves ([`Server::try_shutdown`]).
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
    any::Any,
    io,
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc, Condvar, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// How long a stop waits by default; see [`ExportConfig::drain_wait`].
pub const DEFAULT_DRAIN_WAIT: Duration = Duration::from_secs(5);
/// How long the accept loop rests after a failure it cannot classify, so one
/// that persists is neither a hot loop nor a silent one.
const ACCEPT_REST: Duration = Duration::from_millis(10);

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
    /// How long a stop waits for the accept loop and the connection threads
    /// to end once they were told to, before the export reports the calls
    /// still being served ([`Unjoined`]). The kernel is not released while
    /// one is; [`DEFAULT_DRAIN_WAIT`] by default. A wait too long for the
    /// clock has no deadline.
    pub drain_wait: Duration,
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
            companion_spill_dir: None,
            companion_resident_bytes: crate::apple_double::companions::RESIDENT_BYTES,
            companions_held: crate::apple_double::companions::HELD,
            drain_wait: DEFAULT_DRAIN_WAIT,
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
}

struct Shared {
    kernel: Kernel,
    /// The WRITE/COMMIT verifier: fresh for every export.
    verifier: [u8; 8],
    config: ExportConfig,
    counters: Counters,
    stopping: AtomicBool,
    exited: AtomicBool,
    joined: AtomicBool,
    /// Set by the first call that panicked: no later call reaches the kernel.
    terminal: AtomicBool,
    /// Calls being answered on their connection threads.
    active: AtomicUsize,
    panicked_calls: AtomicU32,
    /// The export's threads and what they still owe.
    lifecycle: Mutex<Lifecycle>,
    lifecycle_changed: Condvar,
}
/// The most an accept-wake loopback connect may take, whatever remains of the
/// drain budget: an idle listener, the only loop that needs the wake,
/// connects at once, and a full backlog is already draining.
const WAKE_ACCEPT_WAIT: Duration = Duration::from_millis(20);

#[derive(Default)]
struct Lifecycle {
    /// The stop was asked for.
    stopping: bool,
    /// The accept loop was poked to wake from `accept()`.
    accept_woken: bool,
    /// The accept loop ended.
    accept_exited: bool,
    /// A stop's wait ended with a thread still serving a call.
    drain_timed_out: bool,
    /// The export was dropped with threads alive: the last one to leave
    /// releases the kernel.
    release_on_last_thread: bool,
    release_claimed: bool,
    /// One for the accept loop while it lives and one per connection thread.
    threads: usize,
    accept: Option<JoinHandle<()>>,
    connections: Vec<Connection>,
    /// What the kernel gave back (or `Err(())` if `Kernel::release` panicked),
    /// once no thread was left.
    released: Option<Result<Released, ()>>,
}
/// A connection thread and the socket copy that ends its connection.
struct Connection {
    control: TcpStream,
    thread: JoinHandle<()>,
}
/// A running export.
pub struct Server {
    address: SocketAddr,
    drain_wait: Duration,
    shared: Arc<Shared>,
}
/// The export's threads a stop found still serving calls when its wait ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unjoined {
    /// Threads still running: the accept loop if it has not left, and one
    /// per connection.
    pub threads: usize,
    /// Calls being answered at that moment.
    pub active: usize,
}
/// Why [`Server::try_shutdown`] did not finish cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownError {
    /// Threads did not exit before `drain_wait` expired.
    Unjoined(Unjoined),
    /// All threads exited, then `Kernel::release` panicked during teardown.
    ReleasePanicked,
}
impl std::fmt::Display for ShutdownError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unjoined(unjoined) => write!(f, "{unjoined:?}"),
            Self::ReleasePanicked => write!(f, "export Kernel::release panicked during teardown"),
        }
    }
}
impl std::error::Error for ShutdownError {}
/// What [`Server::try_stop`] answers when the export did not stop cleanly: the
/// export itself, still holding its kernel.
pub struct Unstopped {
    pub server: Server,
    pub error: ShutdownError,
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
            .holding(config.lookups_held);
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
            stopping: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            joined: AtomicBool::new(false),
            terminal: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            panicked_calls: AtomicU32::new(0),
            lifecycle: Mutex::new(Lifecycle {
                threads: 1,
                ..Lifecycle::default()
            }),
            lifecycle_changed: Condvar::new(),
        });
        let accepting = shared.clone();
        let accept = thread::Builder::new()
            .name("layerfs-nfs-accept".into())
            .spawn(move || {
                let _guard = AcceptGuard(Arc::clone(&accepting));
                accept_loop(&listener, &accepting);
            })?;
        locked(&shared).accept = Some(accept);
        let drain_wait = shared.config.drain_wait;
        Ok(Self {
            address,
            drain_wait,
            shared,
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
        Released {
            panicked_calls: self.panicked_calls(),
            ..self.shared.kernel.held()
        }
    }
    /// Calls being answered right now, on their connection threads.
    pub fn active(&self) -> usize {
        self.shared.active.load(Ordering::Acquire)
    }
    /// Failed mutations still holding engine custody.
    pub fn retained_mutations(&self) -> usize {
        self.shared.kernel.retained_count()
    }
    /// Retained mutations whose publication ticket still owes its reply attempt.
    pub fn owed_tickets(&self) -> usize {
        self.shared.kernel.owed_tickets()
    }
    /// Lookup references the export collected, over its life.
    pub fn collected_lookups(&self) -> u64 {
        self.shared.kernel.collected_lookups()
    }
    /// Calls that panicked; each fenced the export.
    pub fn panicked_calls(&self) -> u32 {
        self.shared.panicked_calls.load(Ordering::Acquire)
    }
    /// A call panicked: every later call is answered without the kernel.
    pub fn terminal(&self) -> bool {
        self.shared.terminal.load(Ordering::Acquire)
    }
    /// Whether a Commit refuses this export: a call panicked, or a retained
    /// mutation still owes the reply attempt of its ticket. A failed mutation
    /// that owes nothing keeps a Commit available.
    pub fn commit_refused(&self) -> bool {
        self.terminal() || self.owed_tickets() > 0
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
    /// Stops the export: no call is served after the ones in flight, whose
    /// connections are closed. Wakes the accept loop with one connection of
    /// at most [`WAKE_ACCEPT_WAIT`], then waits up to
    /// [`ExportConfig::drain_wait`] (without a deadline when that is too long
    /// for the clock) for the accept loop and the connection threads to end;
    /// once none is left, releases the synthetic kernel's descriptors and
    /// references and answers what it gave back. A thread still serving a
    /// call is answered as [`Unjoined`] instead, and the kernel stays held
    /// until that thread leaves: the release then waits for this export's
    /// drop or a later call, which does not wait again. The engine mount
    /// itself stays with the caller, who revokes it afterwards.
    ///
    /// The lifecycle lock is a leaf: no thread is joined, no connection is
    /// made and nothing of the kernel is released while it is held.
    pub fn try_shutdown(&self) -> Result<Released, ShutdownError> {
        // A drain wait too long for the clock has no deadline.
        let deadline = Instant::now().checked_add(self.drain_wait);
        let mut lifecycle = locked(&self.shared);
        if let Some(released) = lifecycle.released {
            return released.map_err(|()| ShutdownError::ReleasePanicked);
        }
        let wake_accept =
            (!lifecycle.stopping || !lifecycle.accept_woken) && !lifecycle.accept_exited;
        if !lifecycle.stopping {
            lifecycle.stopping = true;
            self.shared.stopping.store(true, Ordering::Release);
            self.shared.kernel.stop_fence();
            for connection in &lifecycle.connections {
                drop(connection.control.shutdown(Shutdown::Both));
            }
            self.shared.lifecycle_changed.notify_all();
        }
        drop(lifecycle);
        if wake_accept && self.wake_accept(WAKE_ACCEPT_WAIT) {
            locked(&self.shared).accept_woken = true;
        }
        let mut lifecycle = locked(&self.shared);
        if let Some(released) = lifecycle.released {
            return released.map_err(|()| ShutdownError::ReleasePanicked);
        }
        while lifecycle.threads > 0 && !lifecycle.drain_timed_out {
            lifecycle = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    self.shared
                        .lifecycle_changed
                        .wait_timeout(lifecycle, remaining)
                        .map(|(lifecycle, _)| lifecycle)
                        .unwrap_or_else(|poison| poison.into_inner().0)
                }
                None => self
                    .shared
                    .lifecycle_changed
                    .wait(lifecycle)
                    .unwrap_or_else(|poison| poison.into_inner()),
            };
        }
        if lifecycle.threads > 0 {
            lifecycle.drain_timed_out = true;
            // Reaps what already ended; the kernel stays with the rest.
            let accept = lifecycle
                .accept_exited
                .then(|| lifecycle.accept.take())
                .flatten();
            let finished = take_finished(&mut lifecycle);
            let unjoined = Unjoined {
                threads: lifecycle.threads,
                active: self.active(),
            };
            drop(lifecycle);
            reap(accept, finished);
            return Err(ShutdownError::Unjoined(unjoined));
        }
        let (accept, connections) = (
            lifecycle.accept.take(),
            std::mem::take(&mut lifecycle.connections),
        );
        let claim = !lifecycle.release_claimed;
        if claim {
            lifecycle.release_claimed = true;
        }
        drop(lifecycle);
        if claim {
            reap(accept, connections);
            self.shared.joined.store(true, Ordering::Release);
            return finish_release_no_abort(&self.shared)
                .map_err(|()| ShutdownError::ReleasePanicked);
        }
        let mut lifecycle = locked(&self.shared);
        while lifecycle.released.is_none() {
            lifecycle = self
                .shared
                .lifecycle_changed
                .wait(lifecycle)
                .unwrap_or_else(|poison| poison.into_inner());
        }
        lifecycle
            .released
            .expect("released by the thread that claimed it")
            .map_err(|()| ShutdownError::ReleasePanicked)
    }
    /// Wakes the accept loop with one connection, as a client makes one: it
    /// then sees the stop and returns.
    fn wake_accept(&self, timeout: Duration) -> bool {
        if let Ok(poke) = TcpStream::connect_timeout(&self.address, timeout) {
            drop(poke.shutdown(Shutdown::Both));
            true
        } else {
            false
        }
    }
    /// [`Self::try_shutdown`] on an export nothing else holds: the export
    /// comes back with the refusal, still holding its kernel.
    pub fn try_stop(self) -> Result<Released, Unstopped> {
        self.try_shutdown().map_err(|error| Unstopped {
            server: self,
            error,
        })
    }
    /// [`Self::try_shutdown`] for an export that must not outlive its stop:
    /// panics when a thread is still serving a call once the wait ended, or
    /// when `Kernel::release` panicked during teardown.
    pub fn shutdown(&self) -> Released {
        self.try_shutdown().unwrap_or_else(|error| match error {
            ShutdownError::Unjoined(unjoined) => panic!(
                "layerfs-nfs: export did not drain within {:?}: {unjoined:?}",
                self.drain_wait
            ),
            ShutdownError::ReleasePanicked => {
                panic!("layerfs-nfs: export Kernel::release panicked during teardown")
            }
        })
    }
    /// Stops the export as [`Self::shutdown`] does, then drops it.
    pub fn stop(self) -> Released {
        self.shutdown()
    }
}
impl Drop for Server {
    /// A stop that was not asked for is made here, with its bounded wait. A
    /// thread still serving a call afterwards is not waited for: the export
    /// lets go of it and the last thread to leave releases the kernel.
    fn drop(&mut self) {
        let shared = &self.shared;
        let needs_stop = !shared.stopping.load(Ordering::Acquire) || {
            let lifecycle = locked(shared);
            !lifecycle.accept_exited && !lifecycle.accept_woken
        };
        if needs_stop {
            let _ = self.try_shutdown();
        }
        let mut lifecycle = locked(shared);
        if lifecycle.released.is_some() {
            return;
        }
        if lifecycle.threads > 0 {
            lifecycle.release_on_last_thread = true;
            drop(take_all(&mut lifecycle));
            return;
        }
        let (accept, connections) = take_all(&mut lifecycle);
        let claim = !lifecycle.release_claimed;
        if claim {
            lifecycle.release_claimed = true;
        }
        drop(lifecycle);
        if claim {
            reap(accept, connections);
            shared.joined.store(true, Ordering::Release);
            let _ = finish_release_no_abort(shared);
            return;
        }
        let mut lifecycle = locked(shared);
        while lifecycle.released.is_none() {
            lifecycle = shared
                .lifecycle_changed
                .wait(lifecycle)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }
}
/// The lifecycle's state. A leaf lock: nothing that can wait for a thread
/// runs while it is held.
fn locked(shared: &Shared) -> MutexGuard<'_, Lifecycle> {
    shared
        .lifecycle
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}
/// Every handle the lifecycle still holds.
fn take_all(lifecycle: &mut Lifecycle) -> (Option<JoinHandle<()>>, Vec<Connection>) {
    (
        lifecycle.accept.take(),
        std::mem::take(&mut lifecycle.connections),
    )
}
/// The connection threads that already ended; the others stay.
fn take_finished(lifecycle: &mut Lifecycle) -> Vec<Connection> {
    if !lifecycle
        .connections
        .iter()
        .any(|connection| connection.thread.is_finished())
    {
        return Vec::new();
    }
    let (live, finished) = std::mem::take(&mut lifecycle.connections)
        .into_iter()
        .partition(|connection| !connection.thread.is_finished());
    lifecycle.connections = live;
    finished
}
/// Joins threads that already ended or are about to. Never called with the
/// lifecycle held.
fn reap(accept: Option<JoinHandle<()>>, connections: Vec<Connection>) {
    if let Some(accept) = accept {
        drop(accept.join());
    }
    for connection in connections {
        drop(connection.thread.join());
    }
}
/// Releases the kernel for the thread that claimed it, once no export thread
/// is left. A panic on the way out of an unwinding thread must not become a
/// second one, so the release is caught without I/O and recorded cleanly for
/// explicit callers to handle.
fn finish_release_no_abort(shared: &Shared) -> Result<Released, ()> {
    let panicked_calls = shared.panicked_calls.load(Ordering::Acquire);
    let released = catch_unwind(AssertUnwindSafe(|| Released {
        panicked_calls,
        ..shared.kernel.release()
    }))
    .map_err(|_| ());
    let mut lifecycle = locked(shared);
    lifecycle.released = Some(released);
    drop(lifecycle);
    shared.lifecycle_changed.notify_all();
    released
}
/// The accept loop's thread: its end is reported before it is counted out.
struct AcceptGuard(Arc<Shared>);
impl Drop for AcceptGuard {
    fn drop(&mut self) {
        finish_thread(&self.0, true);
    }
}
/// One connection's thread.
struct WorkerGuard(Arc<Shared>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        finish_thread(&self.0, false);
    }
}
/// Counts a thread out and wakes whoever waits for the export's threads. The
/// last thread of a dropped export releases the kernel here.
fn finish_thread(shared: &Shared, accept: bool) {
    let mut lifecycle = locked(shared);
    if accept {
        lifecycle.accept_exited = true;
        shared.exited.store(true, Ordering::Release);
    }
    lifecycle.threads -= 1;
    let claim =
        lifecycle.threads == 0 && lifecycle.release_on_last_thread && !lifecycle.release_claimed;
    if claim {
        lifecycle.release_claimed = true;
    }
    shared.lifecycle_changed.notify_all();
    drop(lifecycle);
    if claim {
        let _ = finish_release_no_abort(shared);
    }
}
fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    let mut resting = false;
    loop {
        if shared.stopping.load(Ordering::Acquire) {
            return;
        }
        let (stream, _) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            Err(error) => {
                if !resting {
                    use std::io::Write;
                    let _ = writeln!(std::io::stderr(), "layerfs-nfs: accept failed: {error}");
                    resting = true;
                }
                let lifecycle = locked(shared);
                if !lifecycle.stopping {
                    drop(
                        shared
                            .lifecycle_changed
                            .wait_timeout(lifecycle, ACCEPT_REST)
                            .unwrap_or_else(|poison| poison.into_inner()),
                    );
                }
                continue;
            }
        };
        resting = false;
        if shared.stopping.load(Ordering::Acquire) {
            return;
        }
        drop(stream.set_nodelay(true));
        let Ok(control) = stream.try_clone() else {
            drop(stream.shutdown(Shutdown::Both));
            continue;
        };
        // The new thread is counted before it is asked for, so a stop that
        // comes in between waits for it too.
        let finished = {
            let mut lifecycle = locked(shared);
            if lifecycle.stopping {
                None
            } else {
                let finished = take_finished(&mut lifecycle);
                lifecycle.threads += 1;
                Some(finished)
            }
        };
        let Some(finished) = finished else {
            drop(stream.shutdown(Shutdown::Both));
            return;
        };
        reap(None, finished);
        let serving = Arc::clone(shared);
        let spawned = thread::Builder::new()
            .name("layerfs-nfs-connection".into())
            .spawn(move || {
                let _guard = WorkerGuard(Arc::clone(&serving));
                connection(stream, &serving);
            });
        match spawned {
            Ok(thread) => {
                let mut lifecycle = locked(shared);
                // A stop that came while the thread was starting has closed
                // the other connections only.
                if lifecycle.stopping {
                    drop(control.shutdown(Shutdown::Both));
                }
                lifecycle.connections.push(Connection { control, thread });
            }
            Err(_) => {
                drop(control.shutdown(Shutdown::Both));
                finish_thread(shared, false);
            }
        }
    }
}
fn connection(mut stream: TcpStream, shared: &Shared) {
    let mut records = rpc::Records::new();
    while let Ok(Some(record)) = records.read(&mut stream) {
        if shared.stopping.load(Ordering::Acquire) {
            return;
        }
        if serve_record(shared, &record, &mut stream).is_err() {
            return;
        }
    }
}
/// Answers one record; `Ok` keeps the connection and `Err` ends it. The reply
/// is attempted once, and every ticket the call owed is released only after
/// that attempt returned. A panic in either stage is kept here: it fences the
/// export and lets go of a Capture waiting for one of those tickets. The
/// fence, the telling of the mount and the composition of the failure reply
/// are contained as well, so the call's reply is still attempted.
fn serve_record(shared: &Shared, record: &[u8], stream: &mut TcpStream) -> io::Result<()> {
    let _active = ActiveCall::enter(shared);
    let mut tickets = Tickets::default();
    let answered = catch_unwind(AssertUnwindSafe(|| {
        if shared.terminal.load(Ordering::Acquire) {
            // A fenced export answers without the kernel.
            terminal_reply(record)
        } else {
            answer(shared, record, &mut tickets)
        }
    }));
    let (write, panicked) = match answered {
        Ok(reply) => (send(stream, reply), false),
        Err(_) => {
            contained(|| fence(shared, "connection call panicked; export fenced terminal"));
            // The call may still hold a ticket whose reply attempt it owed.
            contained(|| shared.kernel.notify_request_retained());
            let reply = catch_unwind(AssertUnwindSafe(|| terminal_reply(record)));
            (
                reply.map_or_else(no_reply, |reply| send(stream, reply)),
                true,
            )
        }
    };
    let fenced = std::cell::Cell::new(panicked);
    let fence_release = || {
        if !fenced.replace(true) {
            fence(
                shared,
                "post-reply ticket release panicked; export fenced terminal",
            );
        }
    };
    if catch_unwind(AssertUnwindSafe(|| {
        tickets.replied(&shared.kernel, fence_release)
    }))
    .is_err()
    {
        contained(fence_release);
        contained(|| shared.kernel.notify_request_retained());
    }
    if write.is_err() {
        drop(stream.shutdown(Shutdown::Both));
    }
    write
}
/// Runs one step of a panicking call's own cleanup. A step that panics itself
/// must not keep the next one, the call's reply above all, from running.
fn contained(step: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(step));
}
/// The connection error of a fenced export that could not compose its reply.
fn no_reply(_: Box<dyn Any + Send>) -> io::Result<()> {
    Err(io::Error::other(
        "a fenced export could not compose the reply of a call",
    ))
}
/// One call being answered, from before the kernel is entered until its
/// reply attempt and ticket release ended.
struct ActiveCall<'a>(&'a Shared);
impl<'a> ActiveCall<'a> {
    fn enter(shared: &'a Shared) -> Self {
        shared.active.fetch_add(1, Ordering::AcqRel);
        Self(shared)
    }
}
impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::AcqRel);
    }
}
/// Fences the export after one of its calls panicked: no later call reaches
/// the kernel and the engine mount is stopped for its requests.
fn fence(shared: &Shared, cause: &'static str) {
    use std::io::Write;
    shared.terminal.store(true, Ordering::SeqCst);
    shared.panicked_calls.fetch_add(1, Ordering::Relaxed);
    shared.kernel.stop_fence();
    let _ = writeln!(std::io::stderr(), "layerfs-nfs: {cause}");
}
/// The single send attempt of one reply; a record that is no call has none.
fn send(stream: &mut TcpStream, reply: Option<Vec<u8>>) -> io::Result<()> {
    match reply {
        Some(reply) => rpc::write_record(stream, &reply),
        None => Ok(()),
    }
}
/// What a fenced export answers: each call its own failure shape, or the RPC
/// refusal of what the export does not serve; nothing for a record that is
/// no call.
fn terminal_reply(record: &[u8]) -> Option<Vec<u8>> {
    let (call, _arguments) = match rpc::parse_call(record) {
        Ok(parsed) => parsed,
        Err(Refused::Reply(reply)) => return Some(reply),
        Err(Refused::Undecodable) => return None,
    };
    let status = match (call.program, call.version) {
        (program::PROGRAM, program::VERSION) => {
            let mut out = rpc::accepted(call.xid, Accept::Success);
            return Some(match program::terminal_io(call.procedure, &mut out) {
                Ok(()) => out.into_bytes(),
                Err(status) => rpc::accepted(call.xid, status).into_bytes(),
            });
        }
        (mount::PROGRAM, mount::VERSION) if call.procedure <= 5 => Accept::SystemErr,
        (mount::PROGRAM, mount::VERSION) => Accept::ProcedureUnavailable,
        (program::PROGRAM, _) | (mount::PROGRAM, _) => Accept::ProgramMismatch { low: 3, high: 3 },
        _ => Accept::ProgramUnavailable,
    };
    Some(rpc::accepted(call.xid, status).into_bytes())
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
