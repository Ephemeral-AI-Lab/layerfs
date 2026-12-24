//! The init stage's inputs: absolute paths only, one per line, in a 0600 file:
//! the three directories of the Sandbox root's overlay (the unpacked image as
//! its read-only lower layer, and the Sandbox's own upper and work
//! directories), the daemon program each of its daemons runs, the cgroup it
//! joins, and the host directories it binds in (records layout 4: the side
//! root's whole `store/` folder, so every sqlite Store's daemon finds its
//! Store there). The init stage starts no daemon; the `daemon` stage reads
//! the same spec to start one, with that daemon's own setup file.
//!
//! What the init stage mounts or opens before it pivots is a path of this
//! host (`root`, `sandbox`, `cgroup`, the overlay's three, `runtime` and a
//! bind's host side); what is used inside the root is a path there
//! (`daemon`, `resolver` and a bind's guest side).
//!
//! A format, not a platform behaviour: it is compiled wherever the crate is and
//! tested without root; only the helper that reads it is Linux only. It is
//! not versioned: the launcher and the helper come from one bundle, and a
//! spec of another field set (the former single `store=` line, or the
//! `config=` line of a spec whose init stage started the one daemon) is
//! refused.
//!
//! The daemon's setup (its keys and every secret in it) is a separate file the
//! helper never reads; this spec names only what the init stage mounts and
//! runs, so it carries no secret. Values may contain `=` (the key ends at the
//! first one); a path may not contain a control character, because the format
//! is line based. A bind is one `bind=<rw|ro>\t<host>\t<guest>` line, which a
//! tab (refused in every path) separates.
//!
//! An optional `runtime=` line names the Sandbox's copy of the bundle's
//! runtime layer (R5, `layerfs_os::runtime`), which the init stage
//! binds read-only at `/layerfs/tools` and starts the daemon through. A
//! spec without it (one written before the runtime layer, or from a bundle
//! that has none) still parses, and that Sandbox reopens unchanged.
//!
//! A `network=<pool>\t<link>` line names the Sandbox's network: the /16
//! pool the launcher checked and wrote the firewall table for, and the host
//! end's name (`network::pool::link_name`). The init stage refuses a spec
//! without one, so no Sandbox's commands run on the machine's network. An
//! optional `resolver=<file>` line names the resolver file the launcher
//! wrote for the Sandbox's commands (`network::resolver`), bound at
//! `/etc/resolv.conf` in their own mount view; the daemon keeps the
//! launcher's.
use crate::network::pool::{Ipv4Net, LINK_PREFIX};
use crate::{Bind, RuntimeError};
use std::{
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

/// The fields every spec has once, in the order they are written; `bind`
/// lines follow them, any number.
const FIELDS: [&str; 7] = [
    "root", "sandbox", "daemon", "cgroup", "lower", "upper", "work",
];
/// The key of a bind line.
const BIND: &str = "bind";
/// The key of the optional runtime line, written once after the fields.
const RUNTIME: &str = "runtime";
/// The key of the network line.
const NETWORK: &str = "network";
/// The key of the optional resolver line.
const RESOLVER: &str = "resolver";

/// The fewest glibc arenas a daemon is limited to.
const ARENAS: usize = 8;
/// A block this large or larger is mapped on its own.
const MAPPED: usize = 8 << 20;
/// Free memory at the end of an arena's heap goes back once it is this large.
const TRIMMED: usize = 512 << 10;
/// How many freed blocks of one size a thread keeps for its next requests.
const KEPT: usize = 16;

/// The daemon's glibc allocator limits, given to the daemon's process alone (a
/// command's environment is cleared).
///
/// One arena per processor and at least [`ARENAS`], where glibc allows eight
/// per processor: memory a thread frees then serves other threads instead of
/// staying in one of dozens of arenas. Fewer costs speed: with eight busy
/// Workspaces on eight processors, two arenas doubled the time of the same
/// Commits and four added a fifth. And a fixed `mmap` threshold of
/// [`MAPPED`], so a block that large (an encode region the pool no longer
/// keeps) goes back to the machine when freed; left alone glibc raises the
/// threshold past such a block once one is freed and keeps every later one.
///
/// Setting that threshold also stops glibc from moving the trim threshold,
/// which stays at 128 KiB, less than the buffer of one 128 KiB read: where such
/// a buffer lies at the end of an arena's heap, each request gave its memory
/// back and faulted it in again, up to a third more instructions for reading a
/// changed file. Whether it lies there is chance, different for each daemon.
/// [`TRIMMED`] keeps it, and is the most an idle arena's heap keeps at its end.
///
/// And [`KEPT`] freed blocks of one size (up to 1 KiB) for each thread, where
/// glibc keeps seven: a change of an overlay asks for four blocks of 1 KiB for
/// each page it changes, SQLite's journal in memory, and frees them together,
/// 12 to 20 for a write of 4 KiB. Each one past the kept ones goes through the
/// arena. More of them save little more and cost memory: with 32, eight busy
/// Workspaces kept 7 MiB more than with seven.
pub(crate) fn allocator_limits() -> String {
    let processors = std::thread::available_parallelism().map_or(1, usize::from);
    let arenas = processors.max(ARENAS);
    format!(
        "glibc.malloc.arena_max={arenas}:glibc.malloc.mmap_threshold={MAPPED}:\
         glibc.malloc.trim_threshold={TRIMMED}:glibc.malloc.tcache_count={KEPT}"
    )
}

/// A Sandbox's network as its spec names it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpecNetwork {
    /// The machine's Sandbox pool, a /16.
    pub pool: Ipv4Net,
    /// The host end's name, `lfs<id12>`.
    pub link: String,
}

impl SpecNetwork {
    fn check(&self) -> Result<(), RuntimeError> {
        let name = &self.link;
        let plain = name.len() <= 15
            && name.starts_with(LINK_PREFIX)
            && name.bytes().all(|b| b.is_ascii_alphanumeric());
        if !plain || self.pool.prefix > 30 {
            return Err(RuntimeError::Protocol(FIELD));
        }
        Ok(())
    }
}

/// Where a namespaces Sandbox's daemon mounts its Workspaces, inside the
/// Sandbox's own root (#846): one short path on every machine, the
/// Workspace's name below it (`/layerfs/workspaces/<name>`). The init stage
/// mounts a tmpfs (0755) there, so no mount point outlives the namespaces
/// and none is in the image or the Sandbox's writable layer.
pub const SANDBOX_MOUNTS: &str = "/layerfs/workspaces";

/// Where the init stage binds the Sandbox's directory in the Sandbox's own
/// root: the daemon's program, setup, overlay databases, log and the root's
/// writable layer, for root alone (the directory is 0700). Commands' view
/// covers it with an empty folder.
pub const SANDBOX_DAEMON: &str = "/layerfs/daemon";

/// Commands' `HOME` in a namespaces Sandbox: its directory's `tmp`, one per
/// Sandbox.
pub const SANDBOX_HOME: &str = "/layerfs/home";

/// Where the side root's `store/` folder is bound in a namespaces Sandbox's
/// root (records layout 4): a sqlite Store `<name>`'s daemon names its file
/// `/layerfs/daemon/stores/<name>/store.sqlite`. Under [`SANDBOX_DAEMON`],
/// which commands see covered.
pub const SANDBOX_STORE: &str = "/layerfs/daemon/stores";

/// The launcher's name-resolution files, which the init stage binds
/// read-only over the Sandbox root's own, so the Sandbox resolves names as
/// the launcher does (Docker Desktop's `host.docker.internal`, a VM's hosts
/// entries, any DNS name). Where the launcher's `resolv.conf` names a
/// server the Sandbox's own network cannot reach (a loopback or IPv6 one),
/// the commands' view has the file the spec's `resolver=` names instead
/// (`network::resolver`). Their place is the root's `/etc`, the image and the Sandbox's own
/// writable layer, never a Workspace: Workspaces are mounted at
/// [`SANDBOX_MOUNTS`], and a diff or a Commit reads nothing else.
pub const RESOLVER_FILES: [&str; 2] = ["/etc/resolv.conf", "/etc/hosts"];

/// One init stage's decoded inputs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelperSpec {
    /// The private root the mount namespace pivots to; a tmpfs is mounted on
    /// it by the init stage. Sibling of `sandbox`, never inside it.
    pub root: PathBuf,
    /// The Sandbox directory, bound at [`SANDBOX_DAEMON`] inside the private
    /// root; its `tmp` also at [`SANDBOX_HOME`].
    pub sandbox: PathBuf,
    /// The daemon executable inside the private root, which every daemon
    /// of the Sandbox runs (each with its own setup file, the `daemon`
    /// stage's `--config`).
    pub daemon: PathBuf,
    /// The cgroup v2 group the Sandbox's init stage joins: its group's leaf
    /// (`namespaces::leaf`), so its daemon and commands are in it too.
    pub cgroup: PathBuf,
    /// The unpacked image: the read-only lower layer of the Sandbox's root.
    pub lower: PathBuf,
    /// The Sandbox's own writable layer, and the overlay's work directory;
    /// both inside its private directory, deleted with it.
    pub upper: PathBuf,
    pub work: PathBuf,
    /// The host directories bound in, in order, after the Sandbox
    /// directory: the side root's `store/` folder read-write at
    /// [`SANDBOX_STORE`] (SQLite's WAL and the writers' directory lock still
    /// see the same inode as every other opener).
    pub binds: Vec<Bind>,
    /// The Sandbox's copy of the bundle's runtime layer, bound read-only,
    /// nosuid and nodev at `/layerfs/tools`; the daemon then starts
    /// through its loader. `None` for a bundle without one, and for a spec
    /// written before it.
    pub runtime: Option<PathBuf>,
    /// The Sandbox's network; the init stage refuses a spec without one.
    pub network: Option<SpecNetwork>,
    /// The resolver file the launcher wrote for the Sandbox's commands,
    /// bound at `/etc/resolv.conf` in their own mount view (the daemon's
    /// keeps the launcher's); `None`: both views have the launcher's own.
    pub resolver: Option<PathBuf>,
}

impl HelperSpec {
    /// The guest paths the init stage binds [`RESOLVER_FILES`] at. Refused
    /// when one would land in the Sandbox directory (where its Workspaces
    /// are mounted) or in a bind, which a resolver file must never enter.
    pub fn resolver_targets(&self) -> Result<Vec<PathBuf>, String> {
        let mounted =
            std::iter::once(&self.sandbox).chain(self.binds.iter().map(|bind| &bind.guest));
        let mounted: Vec<&PathBuf> = mounted.collect();
        let mut targets = Vec::new();
        for file in RESOLVER_FILES {
            let target = PathBuf::from(file);
            if let Some(holder) = mounted.iter().find(|path| target.starts_with(path)) {
                return Err(format!(
                    "{} is inside {}, which the Sandbox mounts, so the resolver files cannot be bound",
                    target.display(),
                    holder.display()
                ));
            }
            targets.push(target);
        }
        Ok(targets)
    }

    /// Encodes the fields and the binds; refuses a path that is not
    /// absolute, has `.` or `..` components, or holds a control character.
    pub fn encode(&self) -> Result<Vec<u8>, RuntimeError> {
        let mut out = Vec::new();
        for (index, (field, path)) in self.fields().into_iter().enumerate() {
            check(path)?;
            if index >= LAYERS {
                check_overlay(path)?;
            }
            out.extend_from_slice(field.as_bytes());
            out.push(b'=');
            out.extend_from_slice(text(path)?.as_bytes());
            out.push(b'\n');
        }
        if let Some(runtime) = &self.runtime {
            check(runtime)?;
            out.extend_from_slice(format!("{RUNTIME}={}\n", text(runtime)?).as_bytes());
        }
        if let Some(network) = &self.network {
            network.check()?;
            let line = format!("{NETWORK}={}\t{}\n", network.pool, network.link);
            out.extend_from_slice(line.as_bytes());
        }
        if let Some(resolver) = &self.resolver {
            check(resolver)?;
            out.extend_from_slice(format!("{RESOLVER}={}\n", text(resolver)?).as_bytes());
        }
        for bind in &self.binds {
            check(&bind.host)?;
            check(&bind.guest)?;
            let mode = if bind.read_write { "rw" } else { "ro" };
            let line = format!(
                "{BIND}={mode}\t{}\t{}\n",
                text(&bind.host)?,
                text(&bind.guest)?
            );
            out.extend_from_slice(line.as_bytes());
        }
        Ok(out)
    }

    /// Decodes a spec written by [`Self::encode`]: exactly the seven fields,
    /// each once, in any order, the runtime at most once, and any number of
    /// binds, kept in order.
    pub fn parse(bytes: &[u8]) -> Result<Self, RuntimeError> {
        if bytes.len() > MAX {
            return Err(RuntimeError::Protocol(PATH));
        }
        let text = std::str::from_utf8(bytes).map_err(|_| RuntimeError::Protocol(PATH))?;
        let mut values: [Option<PathBuf>; 7] = Default::default();
        let mut binds = Vec::new();
        let mut runtime = None;
        let mut network = None;
        let mut resolver = None;
        for line in text.lines() {
            let (key, value) = line.split_once('=').ok_or(RuntimeError::Protocol(FIELD))?;
            if key == BIND {
                binds.push(parse_bind(value)?);
                continue;
            }
            if key == RUNTIME {
                let path = PathBuf::from(value);
                check(&path)?;
                if runtime.replace(path).is_some() {
                    return Err(RuntimeError::Protocol(FIELD));
                }
                continue;
            }
            if key == NETWORK {
                let (pool, link) = value
                    .split_once('\t')
                    .ok_or(RuntimeError::Protocol(FIELD))?;
                let pool = Ipv4Net::parse(pool).ok_or(RuntimeError::Protocol(FIELD))?;
                let named = SpecNetwork {
                    pool,
                    link: link.to_owned(),
                };
                named.check()?;
                if network.replace(named).is_some() {
                    return Err(RuntimeError::Protocol(FIELD));
                }
                continue;
            }
            if key == RESOLVER {
                let path = PathBuf::from(value);
                check(&path)?;
                if resolver.replace(path).is_some() {
                    return Err(RuntimeError::Protocol(FIELD));
                }
                continue;
            }
            let index = FIELDS
                .iter()
                .position(|name| *name == key)
                .ok_or(RuntimeError::Protocol(FIELD))?;
            if values[index].is_some() {
                return Err(RuntimeError::Protocol(FIELD));
            }
            let path = PathBuf::from(value);
            check(&path)?;
            values[index] = Some(path);
        }
        let mut take = |index: usize| values[index].take().ok_or(RuntimeError::Protocol(FIELD));
        let spec = Self {
            root: take(0)?,
            sandbox: take(1)?,
            daemon: take(2)?,
            cgroup: take(3)?,
            lower: take(4)?,
            upper: take(5)?,
            work: take(6)?,
            binds,
            runtime,
            network,
            resolver,
        };
        for path in [&spec.lower, &spec.upper, &spec.work] {
            check_overlay(path)?;
        }
        Ok(spec)
    }

    /// The command line of a daemon whose setup is `config` (a path inside
    /// the Sandbox's root), inside that root. With a runtime
    /// layer (R5) the daemon runs through its loader on its libraries only
    /// (`--inhibit-cache --library-path`), and `LAYERFS_SANDBOX_RUNTIME`
    /// tells it the runtime; without one it runs on the image's own loader
    /// and libraries, as before. Either way it is given the allocator limits
    /// above; the caller sets the rest of its environment.
    pub fn daemon_command(&self, config: &Path) -> Result<std::process::Command, RuntimeError> {
        use crate::backend::namespaces::linux::runtime::GUEST;
        use layerfs_os::runtime::{command, ENVIRONMENT};
        let mut daemon = match &self.runtime {
            Some(_) => {
                let mut daemon = command(Path::new(GUEST), &self.daemon).ok_or(
                    RuntimeError::Unsupported("this architecture has no Sandbox runtime layer"),
                )?;
                daemon.env(ENVIRONMENT, GUEST);
                daemon
            }
            None => std::process::Command::new(&self.daemon),
        };
        daemon.env("GLIBC_TUNABLES", allocator_limits());
        daemon.arg("--config").arg(config);
        Ok(daemon)
    }

    fn fields(&self) -> [(&'static str, &Path); 7] {
        [
            (FIELDS[0], &self.root),
            (FIELDS[1], &self.sandbox),
            (FIELDS[2], &self.daemon),
            (FIELDS[3], &self.cgroup),
            (FIELDS[4], &self.lower),
            (FIELDS[5], &self.upper),
            (FIELDS[6], &self.work),
        ]
    }
}

/// One `bind=` value: `rw` or `ro`, the host path and the guest path,
/// separated by tabs.
fn parse_bind(value: &str) -> Result<Bind, RuntimeError> {
    let mut parts = value.split('\t');
    let (Some(mode), Some(host), Some(guest), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(RuntimeError::Protocol(FIELD));
    };
    let read_write = match mode {
        "rw" => true,
        "ro" => false,
        _ => return Err(RuntimeError::Protocol(FIELD)),
    };
    let (host, guest) = (PathBuf::from(host), PathBuf::from(guest));
    check(&host)?;
    check(&guest)?;
    Ok(Bind {
        host,
        guest,
        read_write,
    })
}

/// A path's text: UTF-8, else refused.
fn text(path: &Path) -> Result<&str, RuntimeError> {
    path.to_str().ok_or(RuntimeError::Protocol(PATH))
}

/// The largest spec accepted: the seven paths and the binds, each well
/// under a page.
const MAX: usize = 8192;

/// Rejects a path the line format cannot carry or the init stage cannot
/// mount: relative, `..`/`.`, a control character, or longer than [`MAX`].
fn check(path: &Path) -> Result<(), RuntimeError> {
    let text = path.to_str().ok_or(RuntimeError::Protocol(PATH))?;
    if !path.is_absolute()
        || text.len() > MAX
        || text
            .chars()
            .any(|c| c == '\n' || c == '\r' || c == '\0' || c == '\t')
        || (path.components()).any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(RuntimeError::Protocol(PATH));
    }
    Ok(())
}

/// The three fields from here on are the Sandbox root's overlay.
const LAYERS: usize = 4;

/// The three overlay paths travel in one mount option string, where `,`
/// separates options and `:` would separate layers, so neither may appear.
fn check_overlay(path: &Path) -> Result<(), RuntimeError> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.iter().any(|byte| matches!(byte, b',' | b':')) {
        return Err(RuntimeError::Protocol("an overlay path holds a `,` or `:`"));
    }
    Ok(())
}

/// Path text is UTF-8, absolute and free of control characters.
const PATH: &str = "helper spec path";
/// A line that is not one known field or a well-formed bind, or a field
/// given twice or not at all.
const FIELD: &str = "helper spec field";
