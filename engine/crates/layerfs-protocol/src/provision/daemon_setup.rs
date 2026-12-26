//! Bounded private deployment configuration, kept out of container env/argv.
use crate::{
    provision::{install::ControlError, store::DaemonStore},
    wire::{Reader, Writer},
};
use std::fmt;
const MAGIC: &[u8] = b"LFSD\x09";
/// Explicit daemon startup resources; these are windows/admission, not file caps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DaemonLimits {
    /// Ordinary control connections; one additional slot is reserved for startup.
    pub connections: u16,
    /// Maximum blocking I/O wait during authentication and the first metadata record.
    /// Cleared before product operations; never applies to commands.
    pub handshake_ms: u32,
    /// A control connection that stays parked in `receive()` (no operation in
    /// flight) this long is reclaimable when admission is refused (#547 slice 4).
    pub idle_ttl_ms: u32,
    /// A decoded request whose execution is still in flight this long is
    /// expired: its slot is freed, its socket is closed and the caller
    /// observes `Unavailable { outcome: unknown }` (#547 slice 5).
    pub request_deadline_ms: u32,
    /// Shared immutable cache allowance, separate from whole-process memory.
    pub cache_bytes: u64,
    /// Explicit simultaneously admitted Workspace count.
    pub namespaces: u32,
    /// Explicit Overlay pager suggestion, not a resident ceiling.
    pub pager_kib: u32,
    /// Unconsumed local inode serials below which a create makes one early
    /// reservation attempt. Zero makes none before the range is exhausted.
    pub serial_low_water: u64,
}
/// Private configuration for one real daemon; caller supplies all policy/resource values.
#[derive(Clone, Eq, PartialEq)]
pub struct DaemonSetup {
    /// TCP listen address; selected explicitly by deployment.
    pub listen: String,
    /// Daemon Noise static secret, stored only in a protected file.
    pub private_key: [u8; 32],
    /// Authorized controller's static public key.
    pub control_peer: [u8; 32],
    /// The kernel filesystem route this daemon serves.
    pub route: KernelRoute,
    /// Separate per-daemon Overlay file.
    pub overlay: String,
    /// Workspace mount directory root; no per-command launcher exists.
    pub mounts: String,
    /// Ordinary command uid, distinct from daemon uid.
    pub command_uid: u32,
    /// Ordinary command gid, with no privileged supplementary groups injected.
    pub command_gid: u32,
    /// Explicit startup resource settings.
    pub limits: DaemonLimits,
    /// The Store this daemon opens.
    pub store: DaemonStore,
    /// Opt-in idle ending (host mode). `None`, the daemon never ends by
    /// itself. Encoded as an optional trailing section, so a setup without
    /// it has exactly the bytes it had before the field existed.
    pub idle_exit: Option<IdleExit>,
}
/// The one line a daemon that ended by its [`IdleExit`] writes to its log
/// (stderr) before it exits 0, so its launcher can tell an idle exit from a
/// crash, which writes neither.
pub const IDLE_EXIT_MARKER: &str = "LAYERFS_DAEMON_IDLE_EXIT";
/// The daemon ends by itself once it has held no Workspace for `after_ms`
/// and it took its launcher's environment guard without waiting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdleExit {
    /// Quiet period with no bound Workspace and no bind in flight; any bind
    /// restarts it. Non-zero.
    pub after_ms: u32,
    /// Absolute path of the environment's guard file, which the launcher
    /// holds with an exclusive `flock` across placement and mount. The
    /// daemon opens it read-only and never creates or writes it.
    pub guard: String,
}
impl DaemonSetup {
    /// Encodes one bounded private config. No operation/flow byte limit is implied.
    pub fn encode(&self) -> Result<Vec<u8>, ControlError> {
        self.check()?;
        let mut out = Writer::new(MAGIC);
        for v in [&self.listen, &self.overlay, &self.mounts] {
            out.blob(v.as_bytes())?;
        }
        out.put(&self.private_key)?;
        out.put(&self.control_peer)?;
        out.put(&self.command_uid.to_be_bytes())?;
        out.put(&self.command_gid.to_be_bytes())?;
        let l = self.limits;
        out.put(&l.connections.to_be_bytes())?;
        out.put(&l.handshake_ms.to_be_bytes())?;
        out.put(&l.idle_ttl_ms.to_be_bytes())?;
        out.put(&l.request_deadline_ms.to_be_bytes())?;
        out.put(&l.cache_bytes.to_be_bytes())?;
        for v in [l.namespaces, l.pager_kib] {
            out.put(&v.to_be_bytes())?;
        }
        out.put(&l.serial_low_water.to_be_bytes())?;
        out.byte(match self.route {
            KernelRoute::Fuse => 0,
            KernelRoute::Nfs => 1,
            KernelRoute::FuseUser => 2,
        })?;
        self.store.encode(&mut out)?;
        if let Some(idle) = &self.idle_exit {
            out.byte(1)?;
            out.put(&idle.after_ms.to_be_bytes())?;
            out.blob(idle.guard.as_bytes())?;
        }
        if out.0.len() > 8192 {
            return Err(ControlError("daemon setup exceeds 8192 bytes"));
        }
        Ok(out.0)
    }
    /// Decodes exactly one config without fallback or profile selection.
    pub fn decode(bytes: &[u8]) -> Result<Self, ControlError> {
        if bytes.len() > 8192 {
            return Err(ControlError("daemon setup exceeds 8192 bytes"));
        }
        let mut input = Reader::new(bytes, MAGIC)?;
        let listen = input.text(128)?;
        let overlay = input.text(4096)?;
        let mounts = input.text(4096)?;
        let private_key = input.array()?;
        let control_peer = input.array()?;
        let command_uid = u32::from_be_bytes(input.array()?);
        let command_gid = u32::from_be_bytes(input.array()?);
        let limits = DaemonLimits {
            connections: u16::from_be_bytes(input.array()?),
            handshake_ms: u32::from_be_bytes(input.array()?),
            idle_ttl_ms: u32::from_be_bytes(input.array()?),
            request_deadline_ms: u32::from_be_bytes(input.array()?),
            cache_bytes: u64::from_be_bytes(input.array()?),
            namespaces: u32::from_be_bytes(input.array()?),
            pager_kib: u32::from_be_bytes(input.array()?),
            serial_low_water: u64::from_be_bytes(input.array()?),
        };
        let route = match input.byte()? {
            0 => KernelRoute::Fuse,
            1 => KernelRoute::Nfs,
            2 => KernelRoute::FuseUser,
            _ => return Err(ControlError("daemon route")),
        };
        let store = DaemonStore::decode(&mut input)?;
        let idle_exit = if input.at_end() {
            None
        } else {
            if input.byte()? != 1 {
                return Err(ControlError("daemon idle exit"));
            }
            Some(IdleExit {
                after_ms: u32::from_be_bytes(input.array()?),
                guard: input.text(4096)?,
            })
        };
        input.finish()?;
        let value = Self {
            listen,
            private_key,
            control_peer,
            route,
            overlay,
            mounts,
            command_uid,
            command_gid,
            limits,
            store,
            idle_exit,
        };
        value.check()?;
        Ok(value)
    }
    fn check(&self) -> Result<(), ControlError> {
        if self.listen.parse::<std::net::SocketAddr>().is_err()
            || self.private_key == [0; 32]
            || self.control_peer == [0; 32]
            || self.command_uid == 0
            || self.command_gid == 0
        {
            return Err(ControlError("daemon address/identity"));
        }
        let guard = self.idle_exit.as_ref().map(|idle| &idle.guard);
        if self
            .idle_exit
            .as_ref()
            .is_some_and(|idle| idle.after_ms == 0)
        {
            return Err(ControlError("daemon idle exit"));
        }
        for v in [&self.overlay, &self.mounts].into_iter().chain(guard) {
            let p = std::path::Path::new(v);
            if !p.is_absolute()
                || v.len() > 4096
                || v.as_bytes().contains(&0)
                || p.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir | std::path::Component::CurDir
                    )
                })
            {
                return Err(ControlError("daemon path"));
            }
        }
        let l = self.limits;
        if l.handshake_ms == 0
            || l.idle_ttl_ms == 0
            || l.request_deadline_ms == 0
            || l.connections == 0
            || l.namespaces == 0
            || l.pager_kib == 0
        {
            return Err(ControlError("daemon resources"));
        }
        self.store.valid()
    }
    /// Whether the daemon opens an existing Store at startup (a file or
    /// PostgreSQL), so it starts ready with no install.
    pub fn opens_existing(&self) -> bool {
        self.store.opens_existing()
    }
}
impl fmt::Debug for DaemonSetup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonSetup")
            .field("listen", &self.listen)
            .field("private_key", &"[redacted]")
            .field("control_peer", &self.control_peer)
            .field("route", &self.route)
            .field("overlay", &self.overlay)
            .field("mounts", &self.mounts)
            .field("command_uid", &self.command_uid)
            .field("command_gid", &self.command_gid)
            .field("limits", &self.limits)
            .field("store", &self.store)
            .field("idle_exit", &self.idle_exit)
            .finish()
    }
}

// Small named choices that cross the wire or records.
/// The kernel filesystem route a daemon serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KernelRoute {
    /// A kernel FUSE mount.
    Fuse,
    /// A loopback NFS export.
    Nfs,
    /// A kernel FUSE mount made for an ordinary user (host mode on Linux):
    /// the setuid `fusermount3` helper mounts without `allow_other` (with
    /// it when an Attach asks, [`crate::daemon::Request::AttachWith`]) and
    /// unmounts with `fusermount3 -u`; the daemon is not root and its
    /// commands run as its own identity (`command_uid`/`command_gid` equal
    /// the daemon's).
    FuseUser,
}
impl KernelRoute {
    /// Its stable lowercase name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fuse => "fuse",
            Self::Nfs => "nfs",
            Self::FuseUser => "fuse-user",
        }
    }
    /// The route named `text`, or `None`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "fuse" => Some(Self::Fuse),
            "nfs" => Some(Self::Nfs),
            "fuse-user" => Some(Self::FuseUser),
            _ => None,
        }
    }
}
/// A Store's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StoreKind {
    /// A SQLite Store file.
    Sqlite,
    /// A PostgreSQL Store (#506).
    Postgresql,
}
impl StoreKind {
    /// Its stable lowercase name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgresql => "postgresql",
        }
    }
    /// The kind named `text`, or `None`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "sqlite" => Some(Self::Sqlite),
            "postgresql" => Some(Self::Postgresql),
            _ => None,
        }
    }
}
