//! One export on one loopback TCP listener: MOUNT and NFS on the same port.
//!
//! Each accepted connection is served by its own thread, one call at a time,
//! in arrival order. A call's reply is written first; only after that single
//! send attempt returned are the publication tickets of the mutations it
//! decided released (see [`crate::kernel::mutation::Tickets`]). A dispatch
//! panic answers I/O failure. A release panic cannot change a sent reply.
//! Both fence the export and retain all outstanding tickets. The accept
//! thread owns cleanup, even after a shutdown caller stops waiting.
//! An interrupted Windows attachment keeps its kernel without release.
#[cfg(windows)]
mod windows;
use crate::{
    kernel::{mutation::Tickets, Kernel, Released},
    procedures::{
        mount,
        program::{self, Policy},
    },
    protocol::{
        attributes::Status,
        rpc::{self, Accept, Refused},
    },
};
use layerfs_overlay::KernelMount;
use layerfs_vfs::ports::mount::MountServices;
use std::{
    io,
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
#[cfg(windows)]
use windows::accept_loop;

/// Connections one export serves at once. With all of them taken, a new one
/// takes the place of the oldest that has not named the export ([`Standing`]),
/// and is closed as soon as it is accepted when every one has. The host's
/// client keeps one for NFS, opens a short one for MNT and UMNT, and after a
/// reconnect its old one counts until that connection's thread has seen the
/// end, so sixteen leaves it room. Each costs a thread, two descriptors and the
/// record it is reading.
pub const CONNECTIONS_HELD: usize = 16;
/// Between an accept that failed and the next one: a process out of
/// descriptors is refused at once, so without it the loop would spin.
const PAUSE: Duration = Duration::from_millis(50);
/// The longest one wake of the accept thread may take to connect, and the
/// time that thread then has to end before the next wake.
const WAKE: Duration = Duration::from_millis(100);
const WAKE_PAUSE: Duration = Duration::from_millis(1);

/// Limit a short observation pause to the server's wake interval.
/// Controller calls pass the remaining budget. A connection worker
/// passes its current backoff before switching to an interruptible park.
pub(super) fn wake_pause(budget: Duration) {
    thread::sleep(WAKE_PAUSE.min(budget));
}

/// Called once, on the connection thread, when the export is fenced; it must
/// not block (the daemon revokes the Workspace's publication with it, which
/// wakes a Commit parked behind a ticket the fenced call retained).
pub type OnFence = Arc<dyn Fn() + Send + Sync>;
/// What the export shows and allows. It has no `Debug`, which would print
/// [`path`](Self::path).
#[derive(Clone)]
pub struct ExportConfig {
    /// The path MNT accepts, starting with `/`: it is what admits a client. The
    /// daemon draws a random one for each export, and it is never printed or
    /// recorded.
    pub path: String,
    /// The identity every inode is shown as.
    pub uid: u32,
    pub gid: u32,
    /// Changing procedures answer `NFS3ERR_ROFS`.
    pub read_only: bool,
    /// Present read-only attributes to the Windows system client.
    #[cfg(windows)]
    pub windows_client: bool,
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
    /// Told once when a panic fences the export (see [`OnFence`]).
    pub on_fence: Option<OnFence>,
}
impl ExportConfig {
    /// A writable export with the default reference bound. Unix keeps its
    /// AppleDouble policy. Windows uses ordinary Workspace names for ._* files.
    pub fn writable(path: String, uid: u32, gid: u32) -> Self {
        Self {
            path,
            uid,
            gid,
            read_only: false,
            #[cfg(windows)]
            windows_client: false,
            refuse_apple_double: cfg!(unix),
            lookups_held: crate::kernel::LOOKUPS_HELD,
            cookies_held: crate::kernel::COOKIES_HELD,
            companion_spill_dir: None,
            companion_resident_bytes: crate::apple_double::companions::RESIDENT_BYTES,
            companions_held: crate::apple_double::companions::HELD,
            on_fence: None,
        }
    }

    /// Check before acquiring a mount or handing a scratch path to the kernel.
    /// Companion setup and release can remove the configured spill directory.
    pub fn check_host(&self) -> io::Result<()> {
        if !cfg!(unix) && (self.refuse_apple_double || self.companion_spill_dir.is_some()) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "AppleDouble companions and spill directories require Unix",
            ));
        }
        Ok(())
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

struct Shared {
    kernel: Kernel,
    /// The WRITE/COMMIT verifier: fresh for every export.
    verifier: [u8; 8],
    config: ExportConfig,
    #[cfg(windows)]
    directory: Option<crate::procedures::unc::Directory>,
    counters: Counters,
    /// Why the export stopped serving: the first call or release that
    /// panicked. Set once, never cleared.
    fenced: OnceLock<String>,
    stopping: AtomicBool,
    #[cfg(windows)]
    admission: windows::Admission,
    #[cfg(windows)]
    worker_failed: AtomicBool,
    #[cfg(windows)]
    mount_replies: AtomicU64,
    #[cfg(windows)]
    granting: AtomicU64,
    #[cfg(windows)]
    unmount_replies: AtomicU64,
    #[cfg(windows)]
    records: crate::windows_stream::Records,
    exited: AtomicBool,
    joined: AtomicBool,
}
impl Shared {
    /// Fences the export for good: the engine fence stops (a call waiting on
    /// an owner job returns at once), one line goes to stderr and the owner
    /// is told ([`ExportConfig::on_fence`]). Only the first cause is kept.
    fn fence(&self, cause: String) {
        let line = format!("layerfs-nfs: export fenced: {cause}\n");
        if self.fenced.set(cause).is_err() {
            return;
        }
        self.kernel.fence.stop();
        if let Some(on_fence) = &self.config.on_fence {
            on_fence();
        }
        // Revoke before a slow diagnostic, and tolerate a closed stderr.
        drop(io::Write::write_all(&mut io::stderr(), line.as_bytes()));
    }
}
/// The accept thread and the last holdings, under one short lock that no
/// I/O, sleep or join ever runs under.
#[derive(Default)]
struct Lifecycle {
    #[cfg(not(windows))]
    accept: Option<JoinHandle<Released>>,
    #[cfg(windows)]
    accept: Option<JoinHandle<Option<Released>>>,
    /// The listener once more: a shutdown stops new waits on it, then gives
    /// its descriptor back to connect with, in a process that may have no
    /// other left.
    spare: Option<TcpListener>,
    released: Option<Result<Released, ()>>,
}
/// One accepted connection.
struct Connection {
    /// Its stream once more, to shut it down.
    control: TcpStream,
    thread: JoinHandle<()>,
    standing: Arc<Standing>,
}
/// Whether a connection has named the export, with its path or a handle of it
/// ([`names_export`]), or was ended before it did. Each connection leaves
/// `NEW` once, so none is ended while it runs a call on the export.
#[derive(Default)]
struct Standing(AtomicU8);
impl Standing {
    const NEW: u8 = 0;
    const NAMED: u8 = 1;
    const ENDED: u8 = 2;
    /// False when the connection stood elsewhere already.
    fn leave_new(&self, to: u8) -> bool {
        self.0
            .compare_exchange(Self::NEW, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    fn ended(&self) -> bool {
        self.0.load(Ordering::Acquire) == Self::ENDED
    }
}
/// A running export.
pub struct Server {
    address: SocketAddr,
    shared: Arc<Shared>,
    lifecycle: Mutex<Lifecycle>,
}
impl Server {
    /// Serves the engine mount `mount` over `services` on `listener`.
    pub fn start(
        listener: TcpListener,
        services: Arc<dyn MountServices>,
        mount: KernelMount,
        config: ExportConfig,
    ) -> io::Result<Self> {
        Self::start_for_client(
            listener,
            services,
            mount,
            config,
            #[cfg(windows)]
            false,
        )
    }

    /// Windows UNC export. Ordinary NFS and drive exports keep
    /// their normal replacement rules. Only UNC protects same-parent names.
    #[cfg(windows)]
    pub fn start_windows_unc(
        listener: TcpListener,
        services: Arc<dyn MountServices>,
        mount: KernelMount,
        config: ExportConfig,
    ) -> io::Result<Self> {
        if !config.windows_client {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a Windows UNC client configuration",
            ));
        }
        Self::start_for_client(listener, services, mount, config, true)
    }

    fn start_for_client(
        listener: TcpListener,
        services: Arc<dyn MountServices>,
        mount: KernelMount,
        config: ExportConfig,
        #[cfg(windows)] unc: bool,
    ) -> io::Result<Self> {
        config.check_host()?;
        let address = listener.local_addr()?;
        #[cfg(windows)]
        let directory = if unc && !config.read_only {
            crate::procedures::unc::Directory::parse(&config.path)
        } else {
            None
        };
        #[cfg(windows)]
        {
            let name = config.path.strip_prefix('/').unwrap_or_default();
            if !address.is_ipv4()
                || !address.ip().is_loopback()
                || name.is_empty()
                || (unc && config.path == crate::procedures::unc::SHARE)
                || name.len() > 255
                || (directory.is_none()
                    && !name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected IPv4 loopback and a valid export name",
                ));
            }
        }
        #[cfg(windows)]
        listener.set_nonblocking(true)?;
        let spare = listener.try_clone()?;
        #[cfg(windows)]
        spare.set_nonblocking(true)?;
        let kernel = Kernel::new(services, mount, config.uid, config.gid)
            .refusing_apple_double(config.refuse_apple_double)
            .holding(config.lookups_held)
            .holding_cookies(config.cookies_held);
        #[cfg(windows)]
        let kernel = kernel
            .hiding_write_bits(config.windows_client && config.read_only)
            .windows_unc(unc);
        kernel.configure_companions(
            config.companion_spill_dir.clone(),
            config.companion_resident_bytes,
            config.companions_held,
        );
        let shared = Arc::new(Shared {
            kernel,
            verifier: fresh_verifier(),
            config,
            #[cfg(windows)]
            directory,
            counters: Counters::default(),
            fenced: OnceLock::new(),
            stopping: AtomicBool::new(false),
            #[cfg(windows)]
            admission: windows::Admission::default(),
            #[cfg(windows)]
            worker_failed: AtomicBool::new(false),
            #[cfg(windows)]
            mount_replies: AtomicU64::new(0),
            #[cfg(windows)]
            granting: AtomicU64::new(0),
            #[cfg(windows)]
            unmount_replies: AtomicU64::new(0),
            #[cfg(windows)]
            records: crate::windows_stream::Records::default(),
            exited: AtomicBool::new(false),
            joined: AtomicBool::new(false),
        });
        let accepting = shared.clone();
        let accept = thread::Builder::new()
            .name("layerfs-nfs-accept".into())
            .spawn(move || accept_loop(listener, &accepting))?;
        Ok(Self {
            address,
            shared,
            lifecycle: Mutex::new(Lifecycle {
                accept: Some(accept),
                spare: Some(spare),
                released: None,
            }),
        })
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }
    /// The path MNT accepts, for the client's mount helper only (see
    /// [`ExportConfig::path`]).
    pub fn path(&self) -> &str {
        &self.shared.config.path
    }
    pub fn counters(&self) -> Vec<Count> {
        self.shared.counters.snapshot()
    }
    /// The synthetic kernel's current holdings.
    pub fn held(&self) -> Released {
        self.shared.kernel.held()
    }
    /// Status reads never wait on a descriptor or companion table.
    pub fn retained(&self) -> usize {
        self.shared.kernel.retained_count()
    }
    pub fn collected(&self) -> u64 {
        self.shared.kernel.collected.load(Ordering::Relaxed)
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
    #[cfg(unix)]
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
    /// A published export only stops after detach has been established.
    pub fn stopping(&self) -> bool {
        self.shared.stopping.load(Ordering::Acquire)
    }
    pub fn exited(&self) -> bool {
        self.shared.exited.load(Ordering::Acquire)
    }
    pub fn joined(&self) -> bool {
        self.shared.joined.load(Ordering::Acquire)
    }
    /// A refused detach must reject even calls that use only cached data.
    /// Publication has already been revoked by the owner.
    pub fn revoke(&self) {
        self.shared.kernel.fence.stop();
    }
    /// Why a panic fenced this export, when one did (see the module).
    pub fn fenced(&self) -> Option<String> {
        self.shared.fenced.get().cloned()
    }
    /// Stop accepting, join the connections and release their holdings once.
    pub fn stop(self) -> Released {
        self.shutdown()
    }
    pub fn shutdown(&self) -> Released {
        self.drain(None)
            .expect("unbounded drain")
            .expect("NFS teardown panicked")
    }
    /// A timeout leaves the accept thread in charge of the entire drain,
    /// including any blocking file closes and lookup releases. Every caller
    /// observes the same result. Even with no time to wait we initiate one
    /// loopback wake (up to 1 ms). An overflowing deadline waits indefinitely.
    pub fn try_shutdown(&self, wait: Duration) -> Option<Released> {
        self.drain(Instant::now().checked_add(wait))
            .map(|result| result.expect("NFS teardown panicked"))
    }
    fn lifecycle(&self) -> std::sync::MutexGuard<'_, Lifecycle> {
        self.lifecycle
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
    fn drain(&self, deadline: Option<Instant>) -> Option<Result<Released, ()>> {
        self.shared.stopping.store(true, Ordering::Release);
        // Give a process out of descriptors one back for the wake. Prevent
        // the listener from entering a new blocking accept with it.
        let spare = self.lifecycle().spare.take();
        if let Some(spare) = spare {
            drop(spare.set_nonblocking(true));
        }
        loop {
            let mut state = self.lifecycle();
            if let Some(done) = state.released {
                return Some(done);
            }
            let wake = !self.exited();
            if state
                .accept
                .as_ref()
                .is_some_and(|thread| thread.is_finished() || (!wake && deadline.is_none()))
            {
                let thread = state.accept.take().expect("checked");
                drop(state);
                let result = thread.join().map_err(|_| ());
                #[cfg(windows)]
                let result = result.and_then(|release| release.ok_or(()));
                self.lifecycle().released = Some(result);
                return Some(result);
            }
            #[cfg(windows)]
            if let Some(worker) = &state.accept {
                worker.thread().unpark();
            }
            drop(state);
            let left = deadline.map_or(WAKE, |end| end.saturating_duration_since(Instant::now()));
            // Nonblocking mode prevents the next wait but need not wake an
            // accept already asleep. A zero-budget caller may be the last.
            #[cfg(not(windows))]
            if wake {
                drop(TcpStream::connect_timeout(
                    &self.address,
                    left.clamp(WAKE_PAUSE, WAKE),
                ));
            }
            if left.is_zero() {
                return None;
            }
            wake_pause(left);
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.shared.admission.interrupted.load(Ordering::Acquire) {
            return;
        }
        // Never panic a second time if a shutdown already reported failure.
        let _ = self.drain(None);
    }
}
#[cfg(not(windows))]
fn accept_loop(listener: TcpListener, shared: &Arc<Shared>) -> Released {
    let mut connections: Vec<Connection> = Vec::new();
    for stream in listener.incoming() {
        if shared.stopping.load(Ordering::Acquire) {
            break;
        }
        // A closed connection's thread has ended, but its entry still holds a
        // descriptor; forget it, above all when none was left to accept with.
        connections.retain(|connection| !connection.thread.is_finished());
        let Ok(stream) = stream else {
            thread::sleep(PAUSE);
            continue;
        };
        if connections.len() >= CONNECTIONS_HELD && !give_way(&mut connections) {
            // Dropping the stream closes it.
            continue;
        }
        let Ok(control) = stream.try_clone() else {
            thread::sleep(PAUSE);
            continue;
        };
        if let Ok(peer) = Connection::start(stream, control, shared) {
            connections.push(peer);
        }
    }
    drop(listener);
    shared.exited.store(true, Ordering::Release);
    for connection in &connections {
        drop(connection.control.shutdown(Shutdown::Both));
    }
    for connection in connections {
        drop(connection.thread.join());
    }
    shared.joined.store(true, Ordering::Release);
    shared.kernel.release()
}

impl Connection {
    fn start(stream: TcpStream, control: TcpStream, shared: &Arc<Shared>) -> io::Result<Self> {
        drop(stream.set_nodelay(true));
        let serving = shared.clone();
        let standing = Arc::<Standing>::default();
        let own = standing.clone();
        let thread = thread::Builder::new()
            .name("layerfs-nfs-connection".into())
            .spawn(move || connection(stream, &serving, &own))?;
        Ok(Self {
            control,
            thread,
            standing,
        })
    }
}
/// Ends the oldest connection that has not named the export; false when every
/// one has. Its thread waits for a record or answers a call that reaches no
/// file, so the join is short.
fn give_way(connections: &mut Vec<Connection>) -> bool {
    let ended =
        (connections.iter()).position(|connection| connection.standing.leave_new(Standing::ENDED));
    let Some(at) = ended else {
        return false;
    };
    let Connection {
        control, thread, ..
    } = connections.remove(at);
    drop(control.shutdown(Shutdown::Both));
    #[cfg(windows)]
    thread.thread().unpark();
    drop(thread.join());
    true
}
/// Whether `record` is a call that carries the export's path or a handle of it:
/// MNT or UMNT of the path, or an NFS call on a handle, with which every NFS
/// procedure but NULL begins.
fn names_export(shared: &Shared, record: &[u8]) -> bool {
    let Ok((call, mut arguments)) = rpc::parse_call(record) else {
        return false;
    };
    match (call.program, call.version) {
        (program::PROGRAM, program::VERSION) => {
            #[cfg(windows)]
            if shared
                .directory
                .as_ref()
                .is_some_and(|d| d.names_child(call.procedure, &arguments))
            {
                return true;
            }
            program::names_handle(&shared.kernel, call.procedure, &mut arguments)
        }
        (mount::PROGRAM, mount::VERSION) => {
            mount::names_path(&shared.config.path, call.procedure, &mut arguments)
        }
        _ => false,
    }
}
// Keep a valid grant visible through its write and retirement. A failed
// first reply cannot leave the preliminary registry check permanently open.
#[cfg(windows)]
struct GrantReply<'a>(&'a AtomicU64);
#[cfg(windows)]
impl Drop for GrantReply<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

fn connection(stream: TcpStream, shared: &Shared, standing: &Standing) {
    #[cfg(windows)]
    let _exit = crate::windows_stream::WorkerExit(&shared.worker_failed);
    #[cfg(not(windows))]
    let mut stream = stream;
    #[cfg(windows)]
    let mut stream = crate::windows_stream::Stream::new(stream, &shared.records, || {
        shared.stopping.load(Ordering::Acquire) || standing.ended()
    });
    let mut records = rpc::Records::new();
    let mut named = false;
    while let Ok(Some(record)) = records.read(&mut stream) {
        // Records that came before the stream was shut down can still be read.
        if shared.stopping.load(Ordering::Acquire) || standing.ended() {
            return;
        }
        if !named && names_export(shared, &record) {
            if !standing.leave_new(Standing::NAMED) {
                return;
            }
            named = true;
        }
        let mut tickets = Tickets::default();
        #[cfg(windows)]
        let mut observed = mount::Answer::Other;
        let Some(reply) = answer(
            shared,
            &record,
            &mut tickets,
            #[cfg(windows)]
            &mut observed,
        ) else {
            settle(shared, tickets);
            #[cfg(windows)]
            stream.completed(records.buffered(), || {});
            continue;
        };
        // The single reply attempt, then the release of every ticket it
        // owed, whether or not the reply reached the client.
        #[cfg(windows)]
        stream.begin_reply(records.buffered());
        // A controller allowed past the first check can immediately
        // start the drain. Publish pending only after reply admission.
        #[cfg(windows)]
        let _grant = matches!(observed, mount::Answer::Grant).then(|| {
            shared.granting.fetch_add(1, Ordering::Release);
            GrantReply(&shared.granting)
        });
        let sent = rpc::write_record(&mut stream, &reply);
        settle(shared, tickets);
        if sent.is_err() {
            return;
        }
        // Publish grant and UMNT observations after retiring this record. A
        // controller can seal immediately after observing the last UMNT.
        // Buffered data still owns the next record and prevents a seal.
        #[cfg(windows)]
        stream.completed(records.buffered(), || match observed {
            mount::Answer::Grant => {
                shared.mount_replies.fetch_add(1, Ordering::Release);
            }
            mount::Answer::Unmount => {
                shared.unmount_replies.fetch_add(1, Ordering::Release);
            }
            mount::Answer::Other => {}
        });
    }
}
/// The release of one call's tickets; a release that panics fences the
/// export, and what it had not released yet stays unreleased.
fn settle(shared: &Shared, mut tickets: Tickets) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| tickets.replied(&shared.kernel))) {
        shared.fence(format!(
            "a ticket release panicked: {}",
            panicked(&*payload)
        ));
        tickets.retain(&shared.kernel);
    }
}
/// A panic's message, when it carries one.
fn panicked(payload: &(dyn std::any::Any + Send)) -> &str {
    (payload.downcast_ref::<&str>().copied())
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message")
}
/// The answer of a fenced export: `NFS3ERR_IO` with the procedure's failure
/// body, or `SYSTEM_ERR` for a call that has no status to carry it.
fn io_failure(call: &rpc::Call) -> Vec<u8> {
    let mut out = rpc::accepted(call.xid, Accept::Success);
    let nfs = (call.program, call.version) == (program::PROGRAM, program::VERSION);
    if nfs && program::failed(call.procedure, Status::Io, &mut out) {
        return out.into_bytes();
    }
    rpc::accepted(call.xid, Accept::SystemError).into_bytes()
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
fn answer(
    shared: &Shared,
    record: &[u8],
    tickets: &mut Tickets,
    #[cfg(windows)] observed: &mut mount::Answer,
) -> Option<Vec<u8>> {
    let started = Instant::now();
    let (call, mut arguments) = match rpc::parse_call(record) {
        Ok(parsed) => parsed,
        Err(Refused::Reply(reply)) => return Some(reply),
        Err(Refused::Undecodable) => return None,
    };
    if shared.kernel.fence.stopped() {
        return Some(io_failure(&call));
    }
    // A panic is answered as the fenced export answers, after the tickets
    // the call decided were retained: none is released or undone on a guess.
    let served = catch_unwind(AssertUnwindSafe(|| {
        dispatch(
            shared,
            &call,
            &mut arguments,
            tickets,
            #[cfg(windows)]
            observed,
        )
    }));
    let reply = served.unwrap_or_else(|payload| {
        #[cfg(windows)]
        {
            *observed = mount::Answer::Other;
        }
        shared.fence(format!("a call panicked: {}", panicked(&*payload)));
        std::mem::take(tickets).retain(&shared.kernel);
        io_failure(&call)
    });
    shared
        .counters
        .charge(call.program, call.procedure, started);
    Some(reply)
}
/// The reply to one decoded call.
fn dispatch(
    shared: &Shared,
    call: &rpc::Call,
    arguments: &mut crate::protocol::xdr::Reader<'_>,
    tickets: &mut Tickets,
    #[cfg(windows)] observed: &mut mount::Answer,
) -> Vec<u8> {
    let mut out = rpc::accepted(call.xid, Accept::Success);
    #[cfg(windows)]
    let directory_request = shared.directory.as_ref().and_then(|dir| {
        dir.request(call.procedure, arguments)
            .map(|args| (dir, args))
    });
    let result = match (call.program, call.version) {
        #[cfg(windows)]
        (program::PROGRAM, program::VERSION) if directory_request.is_some() => {
            let (directory, args) = directory_request.unwrap();
            directory
                .call(&shared.kernel, call.procedure, args, &mut out)
                .map(|reply| *observed = reply)
        }
        (program::PROGRAM, program::VERSION) => program::call(
            &shared.kernel,
            Policy {
                read_only: shared.config.read_only,
            },
            call.procedure,
            &call.credentials,
            arguments,
            &mut out,
            tickets,
            shared.verifier,
        ),
        (mount::PROGRAM, mount::VERSION) => mount::call(
            &shared.kernel,
            &shared.config.path,
            #[cfg(windows)]
            mount::Observation {
                directory: shared.directory.as_ref(),
                granted: shared.has_granted(),
                answer: observed,
            },
            call.procedure,
            arguments,
            &mut out,
        ),
        (program::PROGRAM, _) => Err(Accept::ProgramMismatch { low: 3, high: 3 }),
        (mount::PROGRAM, _) => Err(Accept::ProgramMismatch { low: 3, high: 3 }),
        _ => Err(Accept::ProgramUnavailable),
    };
    match result {
        Ok(()) => out.into_bytes(),
        Err(status) => rpc::accepted(call.xid, status).into_bytes(),
    }
}
