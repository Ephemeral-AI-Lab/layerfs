//! A host operation's typed request (layerfs-project#108): which operation
//! it is, from the one table of them (R1), with its own fields ([`Call`]),
//! and what both sides give every operation ([`Host`]: the home or worker
//! root, the project, its Store and how the Sandbox is deployed,
//! [`Deploy`]). Fields a request may lack stay optional and are refused
//! where each is used, with the text the untyped request was refused with.
use layerfs_home::reply::values::required;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::open::args::PgSelection;
use layerfs_store::admin::record::store::StoreRecord;
use std::path::PathBuf;

/// One host operation (R1: this table is the only list of them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `sandbox.create`: starts the Sandbox.
    SandboxCreate,
    /// `sandbox.close`: stops it.
    SandboxClose,
    /// `sandbox.list_workspaces`: its daemon's Workspace list.
    ListWorkspaces,
    /// `backend.daemon.connection_failures`: its daemon's control-capacity
    /// read model (#540), a bounded operator read.
    Capacity,
    /// `workspace.mount`.
    Mount,
    /// `workspace.exec`.
    Exec,
    /// `workspace.cancel` (D-11: it rides `sandbox.host` too).
    ExecCancel,
    /// `workspace.commit`.
    Commit,
    /// `workspace.unmount`.
    Unmount,
    /// `backend.daemon.workspace.status`: a Workspace's status.
    Status,
}

/// Every host operation and the name a request carries (`op`). A
/// machine's worker runs exactly these.
pub const OPS: [(Op, &str); 10] = [
    (Op::SandboxCreate, "sandbox.create"),
    (Op::SandboxClose, "sandbox.close"),
    (Op::ListWorkspaces, "sandbox.list_workspaces"),
    (Op::Capacity, layerfs_protocol::daemon::OPERATION),
    (Op::Mount, "workspace.mount"),
    (Op::Exec, "workspace.exec"),
    (Op::ExecCancel, "workspace.cancel"),
    (Op::Commit, "workspace.commit"),
    (Op::Unmount, "workspace.unmount"),
    (Op::Status, "backend.daemon.workspace.status"),
];

impl Op {
    /// The operation named `name`, if it is one.
    pub fn parse(name: &str) -> Option<Self> {
        OPS.iter().find(|(_, n)| *n == name).map(|(op, _)| *op)
    }

    /// Its name.
    pub fn name(self) -> &'static str {
        OPS.iter()
            .find(|(op, _)| *op == self)
            .map_or("", |(_, name)| name)
    }

    /// Whether it only asks the Sandbox's daemon, as `sandbox.get`'s two
    /// reads do (its Workspace list and its capacity model): such an
    /// operation takes no Store lease, opens no Store and writes no record
    /// or folder on the side that runs it (layerfs-project#181).
    pub fn asks_daemon_only(self) -> bool {
        matches!(self, Self::ListWorkspaces | Self::Capacity)
    }

    /// What it does with a PostgreSQL Store's URL on the side that runs it.
    /// A mount may start a daemon that dials it (a create starts none,
    /// records layout 4), a Commit reads its Branch's
    /// head and `expected` there and a status its head: [`StoreUrl::Dialled`].
    /// A close dials it only to end the mount intents a forced unmount left;
    /// where the machine cannot dial it, it hands them back to its caller,
    /// which ends them: [`StoreUrl::Cleanup`]. Every other operation asks only
    /// the Sandbox's daemon, which dials the URL its create gave it (an
    /// unmount that reclaims a gone PostgreSQL daemon hands its intents back
    /// to its caller to end there): [`StoreUrl::Unused`].
    pub fn store_url(self) -> StoreUrl {
        match self {
            Self::Mount | Self::Commit | Self::Status => StoreUrl::Dialled,
            Self::SandboxClose => StoreUrl::Cleanup,
            Self::SandboxCreate
            | Self::ListWorkspaces
            | Self::Capacity
            | Self::Exec
            | Self::ExecCancel
            | Self::Unmount => StoreUrl::Unused,
        }
    }

    /// Whether the Sandbox host process / worker opens the SQLite Store before running `self`.
    /// Only `workspace.status`, `sandbox.close`, and `workspace.commit --expected` touch
    /// `StoreService` in the caller; `Mount`, `Exec`, `ExecCancel`, `Unmount`, and ordinary
    /// `Commit` talk only to the daemon or records.
    pub(super) fn opens_store(self, call: &Call) -> bool {
        match self {
            Self::Status | Self::SandboxClose => true,
            Self::Commit => matches!(
                call,
                Call::Commit {
                    expected: Some(_),
                    ..
                }
            ),
            Self::SandboxCreate
            | Self::ListWorkspaces
            | Self::Capacity
            | Self::Mount
            | Self::Exec
            | Self::ExecCancel
            | Self::Unmount => false,
        }
    }
}

/// What a host operation does with a PostgreSQL Store's URL ([`Op::store_url`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreUrl {
    /// Dialled for its answer: a URL the machine cannot dial refuses it.
    Dialled,
    /// Dialled for a cleanup: the operation runs without a URL the machine
    /// cannot dial (`layerfs_machine::platform::reach` refuses it), and its
    /// caller does the cleanup. Any other reason the URL cannot be made
    /// refuses it, as for [`StoreUrl::Dialled`].
    Cleanup,
    /// Never dialled: the operation runs without it.
    Unused,
}

/// A Commit `message` as a request carries it. The untyped request checked
/// it for every operation (`dispatch::checked`), so every request has one.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Message {
    /// Not sent.
    #[default]
    Absent,
    /// Sent as null.
    Null,
    /// Sent as text.
    Text(String),
    /// Sent as another value: refused before any effect.
    NotText,
}

impl Message {
    /// The message as text, when it is.
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

/// One host operation with its own fields; the operation is its variant.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    /// `sandbox.create`; the image travels in [`Deploy`]. `platform` is a
    /// caller's named platform (#529), checked against the deployment.
    /// `place` is the machine name and Sandbox generation the caller's home
    /// record minted: a worker writes them into its own record, so the
    /// mounts it places carry them (a mount there reads no home record).
    Create {
        platform: Option<String>,
        place: Option<(String, String)>,
    },
    /// `sandbox.close(force)`; `held` names Workspaces the caller records
    /// (a Sandbox it reaches directly, #535 G4).
    Close {
        force: bool,
        held: Option<Vec<String>>,
    },
    /// `sandbox.list_workspaces`, with the Workspace `path` it may name.
    ListWorkspaces { path: Option<String> },
    /// `backend.daemon.connection_failures`: its daemon's control-capacity
    /// read model (#540).
    Capacity,
    /// `workspace.mount(project, branch, { sandbox, name, writeback })`,
    /// on the project the request names (records layout 4); `writeback`
    /// asks the daemon for the kernel's writeback cache (a frame carries it
    /// only when true); `workspaces` is the K a daemon this mount starts
    /// holds at most (its Sandbox's or its machine's, D9); `target` is a
    /// host mount's `--path`, an existing empty folder the daemon mounts
    /// at (host mode); `force` ends a daemon that gave no answer in time
    /// (one-root §3.4a), one started with another address or login of its
    /// Store (#1277) or a host daemon of another build that serves
    /// Workspaces, closing them (§3.4; a frame carries it only when true);
    /// `allow_other` asks a host mount for `allow_other` (#1207; a frame
    /// carries it only when true).
    Mount {
        branch: Option<String>,
        name: Option<String>,
        writeback: bool,
        allow_other: bool,
        workspaces: Option<u32>,
        target: Option<String>,
        force: bool,
        /// The caller of the `workspace.mount` call, when it had one:
        /// kept in the Workspace's record.
        caller: Option<String>,
    },
    /// `workspace.exec(path, command, { cwd, env, stdin })` with its exec
    /// id; `directory` and the Workspace's id (`workspace`) from a caller
    /// that keeps the Workspace's record and the command's (#535 G4); `cwd`
    /// is a folder of the Workspace as a path from its root, `env` its
    /// `K=V` variables and `stdin` its whole standard input (call surface
    /// 2.0); `tag` is the log tag of the call that asked for it, and
    /// `caller` its caller, both kept in the command's record
    /// (layerfs-project#178).
    Exec {
        path: Option<String>,
        directory: Option<String>,
        command: Option<String>,
        cwd: Option<String>,
        env: Vec<String>,
        stdin: Option<Vec<u8>>,
        exec_id: Option<String>,
        workspace: Option<String>,
        tag: Option<String>,
        caller: Option<String>,
    },
    /// `workspace.cancel(path, { exec })`: the command `exec_id` names, or
    /// with none every command running in the Workspace; the Workspace's
    /// id (`workspace`) from a caller that keeps the command's record
    /// (#535 G4), so this side keeps none.
    ExecCancel {
        path: Option<String>,
        exec_id: Option<String>,
        grace_ms: Option<i64>,
        workspace: Option<String>,
    },
    /// `workspace.commit(path, { force, expected })`; a flag a caller did
    /// not send is `None`; `expected` is the Commit id (hex) the Branch's
    /// head must be (call surface 2.0).
    Commit {
        path: Option<String>,
        force: Option<bool>,
        expected: Option<String>,
        /// Who makes the Commit (#1104).
        caller: Option<String>,
        /// Whether the call asked for its long form: the Commit is traced
        /// and its answer has `timings` (layerfs-project#343).
        detail: bool,
    },
    /// `workspace.unmount(path, { discard, force })`.
    Unmount {
        path: Option<String>,
        discard: Option<bool>,
        force: Option<bool>,
    },
    /// A Workspace's status, its changes listed at or below folder `under`
    /// when it names one (call surface 2.0); given `after` (the `next` of
    /// an earlier status) or `limit`, one page of those changes.
    Status {
        path: Option<String>,
        under: Option<String>,
        after: Option<String>,
        limit: Option<i64>,
    },
}

impl Call {
    /// Its operation.
    pub fn op(&self) -> Op {
        match self {
            Self::Create { .. } => Op::SandboxCreate,
            Self::Close { .. } => Op::SandboxClose,
            Self::ListWorkspaces { .. } => Op::ListWorkspaces,
            Self::Capacity => Op::Capacity,
            Self::Mount { .. } => Op::Mount,
            Self::Exec { .. } => Op::Exec,
            Self::ExecCancel { .. } => Op::ExecCancel,
            Self::Commit { .. } => Op::Commit,
            Self::Unmount { .. } => Op::Unmount,
            Self::Status { .. } => Op::Status,
        }
    }

    /// The Workspace path (or name) it names, if any.
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::ListWorkspaces { path }
            | Self::Exec { path, .. }
            | Self::ExecCancel { path, .. }
            | Self::Commit { path, .. }
            | Self::Unmount { path, .. }
            | Self::Status { path, .. } => path.as_deref(),
            _ => None,
        }
    }

    /// The call with its Workspace `path` (a name resolved to its path).
    pub fn at(mut self, resolved: Option<String>) -> Self {
        match &mut self {
            Self::ListWorkspaces { path }
            | Self::Exec { path, .. }
            | Self::ExecCancel { path, .. }
            | Self::Commit { path, .. }
            | Self::Unmount { path, .. }
            | Self::Status { path, .. } => *path = resolved,
            _ => {}
        }
        self
    }
}

/// How the side that runs a host operation deploys its Sandbox (`deploy`):
/// its backend, local root and name prefix, and what [`crate::deploy::resolve`]
/// resolved there.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Deploy {
    /// `native` (macOS) or `namespaces` (Linux).
    pub sandbox: Option<String>,
    /// The local runtime's root (the side's run root, `paths::run_root`).
    pub local_dir: Option<String>,
    /// The Sandbox directory prefix, `layerfs-<home id prefix>-`: a new
    /// Sandbox's run folder is `<prefix><name>`.
    pub container_prefix: Option<String>,
    /// The daemon executable.
    pub daemon: Option<String>,
    /// A namespaces Sandbox's image archive.
    pub image_archive: Option<String>,
    /// A namespaces Sandbox's image digest.
    pub image: Option<String>,
    /// The platform the machine implies for its Sandboxes (`docker`, D-8).
    pub platform: Option<String>,
}

/// What every host operation runs on: the home (or a worker's root), the
/// project and its Store, the Sandbox it names and how it is deployed. A
/// call on a Sandbox the home reaches directly (#535 G4) has no Store
/// record, path or deployment. No `Debug`: it carries the PostgreSQL
/// selection, password included.
#[derive(Clone)]
pub struct Host {
    /// The home, or a worker's root.
    pub home: PathBuf,
    /// The Store's name.
    pub store: String,
    /// The project's name in its Store.
    pub project: String,
    /// The Sandbox it names (`sandbox`).
    pub sandbox: Option<String>,
    /// The Store's record, as the side that runs the call keeps it.
    pub store_record: Option<StoreRecord>,
    /// The path the open-Store cache keys the Store by (`storePath`).
    pub store_path: Option<String>,
    /// How the Sandbox is deployed.
    pub deploy: Option<Deploy>,
    /// A PostgreSQL Store's resolved server, never written (layerfs-store's
    /// `postgresql` selection, H §7.4).
    pub postgresql: Option<PgSelection>,
    /// The request's Commit message.
    pub message: Message,
    /// Where a forwarded command's exec tells, while it runs, that the
    /// command started (`{ exec_started: { stop } }`): the caller that keeps
    /// its record records the stop handle then (layerfs-project#113).
    pub started: Option<std::sync::mpsc::Sender<SdkValue>>,
    /// What a create's daemon adds when it cannot connect to its
    /// PostgreSQL Store's server (`layerfs_machine::platform::loopback_hint`,
    /// from the caller), never written.
    pub reach_hint: Option<String>,
    /// The full records and resolved servers of the Sandbox's other daemons'
    /// Stores (records layout 4, D3), by Store name, never written: a
    /// Workspace call runs on its Workspace's Store ([`Host::select`]), even
    /// on a worker whose disk holds only a thin Store record.
    pub others: Vec<(String, StoreRecord, Option<PgSelection>)>,
}

impl Host {
    /// The Sandbox it names, refused as a missing argument.
    pub fn sandbox(&self) -> Result<&str, SdkRefusal> {
        required(self.sandbox.as_deref(), "sandbox")
    }

    /// Its deployment, when it has one.
    pub fn deploy(&self) -> Option<&Deploy> {
        self.deploy.as_ref()
    }

    /// The request on Store `store` and its project `project` (records
    /// layout 4: a Workspace call runs on its Workspace's Store): the
    /// request itself when it names that Store, else the full record and
    /// server the caller sent among [`Self::others`] (falling back to that
    /// Store's record as this side keeps it) and its path. A Store neither
    /// carried nor recorded on this side is `NoSuchStore`.
    pub fn select(&self, store: &str, project: &str) -> Result<Host, SdkRefusal> {
        let mut host = self.clone();
        host.project = project.to_owned();
        if store == self.store {
            return Ok(host);
        }
        let other = (self.others.iter()).find(|(name, _, _)| name == store);
        let record = match other {
            Some((_, record, _)) => record.clone(),
            None => StoreRecord::read(&self.home, store)?.ok_or_else(|| {
                layerfs_home::reply::outcome::refused(
                    "NoSuchStore",
                    format!("no Store named {store} on this side"),
                )
            })?,
        };
        let postgresql = other.and_then(|(_, _, selection)| selection.clone());
        host.store_path = Some(match record.kind() {
            Ok(layerfs_protocol::StoreKind::Postgresql) => record
                .postgresql_key(&self.home, store)
                .display()
                .to_string(),
            _ => layerfs_home::disk::paths::store_file(&self.home, store)
                .display()
                .to_string(),
        });
        host.store = store.to_owned();
        host.store_record = Some(record);
        host.postgresql = postgresql;
        Ok(host)
    }
}

/// What `sandbox.create` answers once its Sandbox started (`started`): its
/// id on its machine (`sandbox`), name, image, platform, runtime, kernel
/// route and runtime id, and, from a machine's worker, its daemon's
/// endpoint and control keys (`control`), which only the caller reads. A
/// field it did not give is `None`, recorded as null. No `Debug`: `control`
/// holds the daemon's secret.
#[derive(Clone, Default)]
pub struct Started {
    /// Its id on its machine.
    pub sandbox: Option<String>,
    /// Its name.
    pub name: Option<String>,
    /// The image it runs.
    pub image: Option<String>,
    /// Its platform (#529).
    pub platform: Option<String>,
    /// Its runtime, `native` or `namespaces`.
    pub runtime: Option<String>,
    /// Its kernel route.
    pub route: Option<String>,
    /// Its runtime's identity.
    pub runtime_id: Option<String>,
    /// A namespaces Sandbox's own network, `<host end> <guest
    /// address>/31`.
    pub network: Option<String>,
    /// Its daemon's endpoint in the machine and control keys (a worker's).
    pub control: Option<SdkValue>,
    /// True when `serve::create` returned an already-committed runtime matching
    /// the caller's `place` during takeover (no second runtime was started).
    pub existing: bool,
}
