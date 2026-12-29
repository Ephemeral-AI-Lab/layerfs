//! One export on one loopback TCP listener: MOUNT and NFS on the same port.
//!
//! Each accepted connection is served by its own thread, one call at a time,
//! in arrival order. A call's reply is written first; only after that single
//! send attempt returned are the publication tickets of the mutations it
//! decided released (see [`crate::kernel::mutation::Tickets`]). Stop closes the listener and every connection, joins
//! their threads and only then gives back the synthetic kernel's holdings,
//! so no call is running when references are released. On Windows, an
//! interrupted export instead keeps the kernel with the unfinished work.
#[cfg(windows)]
mod windows;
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
    io,
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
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
#[cfg(not(windows))]
const WAKE: Duration = Duration::from_millis(100);
const WAKE_PAUSE: Duration = Duration::from_millis(1);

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
    stopping: AtomicBool,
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
    /// In the order they were accepted.
    connections: Mutex<Vec<Connection>>,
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
    accept: Option<JoinHandle<()>>,
    /// The listener once more: [`Self::shutdown`] stops new waits on it, then
    /// gives its descriptor back to connect with, in a process that may have
    /// no other left.
    spare: Option<TcpListener>,
    #[cfg(windows)]
    mapper: Option<crate::discovery::Mapper>,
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
            stopping: AtomicBool::new(false),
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
            spare: Some(spare),
            #[cfg(windows)]
            mapper: None,
        })
    }
    /// Publish this export's TCP port for MOUNT and NFS v3 over loopback.
    /// The system client queries 111. Port zero selects a test endpoint.
    /// A collision leaves the data server running and does not claim either socket.
    #[cfg(windows)]
    pub fn publish_port(&mut self, port: u16) -> io::Result<SocketAddr> {
        if self.mapper.is_some() || !self.serving() {
            return Err(io::Error::other("expected one live unpublished export"));
        }
        let mapper = crate::discovery::Mapper::start(self.address, port)?;
        mapper.check()?;
        let address = mapper.address();
        self.mapper = Some(mapper);
        Ok(address)
    }

    /// The Workspace root handle was sent in a private MNT or a successful
    /// private child LOOKUP. A public directory MNT never qualifies.
    /// This alone proves neither a drive mapping nor a flush.
    #[cfg(windows)]
    pub fn mount_replied(&self) -> bool {
        self.shared.has_granted()
    }

    /// Completed private MNT or UNC child LOOKUP grants for this export.
    /// A controller can observe a new grant after client idle. Like UMNT,
    /// the count identifies neither a process nor an authorized detach.
    #[cfg(windows)]
    pub fn mount_replies(&self) -> u64 {
        self.shared.mount_replies.load(Ordering::Acquire)
    }

    /// A Workspace grant is being sent or has completed. The controller
    /// can acknowledge an export immediately after receiving its reply.
    /// This only admits a drain. Final release requires a successful send.
    #[cfg(windows)]
    pub fn mount_reply_pending_or_sent(&self) -> bool {
        self.shared.granting.load(Ordering::Acquire) != 0 || self.mount_replied()
    }

    /// Successfully answered UMNT calls for this exact private path or
    /// its public UNC parent after a grant. These can include Windows
    /// probes. Never use the count as permission to detach.
    #[cfg(windows)]
    pub fn unmount_replies(&self) -> u64 {
        self.shared.unmount_replies.load(Ordering::Acquire)
    }

    /// A snapshot of the accept and discovery threads. This cannot establish
    /// that a client mounted the export or that a drive is still mapped.
    #[cfg(windows)]
    pub fn serving(&self) -> bool {
        !self.shared.stopping.load(Ordering::Acquire)
            && !self.shared.worker_failed.load(Ordering::Acquire)
            && self
                .accept
                .as_ref()
                .is_some_and(|thread| !thread.is_finished())
            && self
                .mapper
                .as_ref()
                .is_none_or(|mapper| mapper.check().is_ok())
    }

    /// Only for a controller that explicitly closed and verified its UNC
    /// writers. A redirector may keep idle sockets. Reject partial records
    /// and unknown replies, and prevent dispatch of any later bytes. This
    /// cannot establish whether the OS has dirty buffers of its own.
    #[cfg(windows)]
    pub fn seal_unc(&mut self) -> io::Result<()> {
        if !self.shared.kernel.is_windows_unc() || self.mapper.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a UNC export without discovery",
            ));
        }
        // No worker needs the table lock to finish a request or reply.
        // Admission, reserved reads and final replies share a single limit.
        let deadline = crate::windows_stream::Deadline::unc();
        let _admission = deadline.lock(&self.shared.connections)?;
        self.shared
            .records
            .seal(Some(deadline), || self.serving() && self.mount_replied())?;
        self.shared.stopping.store(true, Ordering::Release);
        Ok(())
    }

    /// Report listener and worker errors to a caller that needs a checked detach.
    #[cfg(windows)]
    pub fn stop_discovery(&mut self) -> io::Result<()> {
        if let Some(mut mapper) = self.mapper.take() {
            mapper.shutdown()?;
        }
        Ok(())
    }

    /// Whether this export refuses all changes.
    #[cfg(windows)]
    pub fn read_only(&self) -> bool {
        self.shared.config.read_only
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
        #[cfg(windows)]
        drop(self.stop_discovery());
        // From here an accept that starts returns at once, so it cannot take
        // the spare descriptor and wait with it; only one already waiting
        // needs the wake below.
        if let Some(spare) = self.spare.take() {
            drop(spare.set_nonblocking(true));
        }
        // Wake the accept thread until it has ended; it sees the flag and
        // returns. A connect can fail for a moment (another thread took the
        // descriptor, no local port is free), and the join would then never
        // return. This repeats no operation: a wake is a signal to this
        // server's own thread, carries no request and changes nothing.
        #[cfg(not(windows))]
        while !accept.is_finished() {
            drop(TcpStream::connect_timeout(&self.address, WAKE));
            thread::sleep(WAKE_PAUSE);
        }
        #[cfg(windows)]
        accept.thread().unpark();
        let accept_ended = accept.join().is_ok();
        self.shared.exited.store(true, Ordering::Release);
        let connections = std::mem::take(
            &mut *self
                .shared
                .connections
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        // On Windows the acceptor also wakes peers when an interrupted
        // controller does not join it. Handle a panicking acceptor here.
        if !cfg!(windows) || !accept_ended {
            for connection in &connections {
                drop(connection.control.shutdown(Shutdown::Both));
                #[cfg(windows)]
                connection.thread.thread().unpark();
            }
        }
        let mut joined = accept_ended;
        for connection in connections {
            joined &= connection.thread.join().is_ok();
        }
        self.shared
            .joined
            .store(!cfg!(windows) || joined, Ordering::Release);
        self.shared.kernel.release()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}
#[cfg(not(windows))]
fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.stopping.load(Ordering::Acquire) {
            shared.exited.store(true, Ordering::Release);
            return;
        }
        let mut connections = shared
            .connections
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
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
            tickets.replied(&shared.kernel);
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
        tickets.replied(&shared.kernel);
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
    let mut out = rpc::accepted(call.xid, Accept::Success);
    #[cfg(windows)]
    let directory_request = shared.directory.as_ref().and_then(|dir| {
        dir.request(call.procedure, &arguments)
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
            &mut arguments,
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
