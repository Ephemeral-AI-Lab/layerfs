//! The one children enumerator (layerfs-project#227 §1.1, from
//! `home/tree.rs`): finds a node from the home's records and lists the
//! nodes directly under it, for a daemon on a worker machine through one
//! inspect `workspaces` read of that worker (`tree/workspaces.rs`).
//!
//! The home's records are read once per [`Reader`] (one read of the record
//! files; no worker, Docker or network is asked, so a state is what the
//! records say), and a worker's Workspace records once per Sandbox. Under
//! the home: every machine with a record, the built-in ones without one,
//! and one a Store or Sandbox names but no record holds (`state: broken,
//! reason: missing`); every Store, sqlite ones included (a sqlite Store
//! names its `machine`); the buckets. One record that cannot be read does
//! not fail the walk (conformance R4 F5): an unreadable machine or Store
//! record is that node with `state: broken, reason: failed`; an unreadable
//! Sandbox record, whose machine is not known, is found by its id alone
//! and listed under no machine, and an unreadable Workspace record, whose
//! Store is not known, is left out.
use super::kind::{Id, Kind};
use super::{Children, Node};
use crate::tree::workspaces::{self, Listed};
use layerfs_home::disk::paths;
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_home::reply::state::{Reason, State};
use layerfs_machine::record::machine::MachineRecord;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::SandboxRecord;
use layerfs_sandbox::status::inventory;
use layerfs_store::admin::record::store::{StoreKind, StoreRecord, StoreRef};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

type Result<T> = std::result::Result<T, SdkRefusal>;
type WorkspaceList = Arc<OnceLock<Result<Vec<Listed>>>>;

/// Finds `id`; `NotFound` when absent.
pub fn locate(home: &Path, id: &Id) -> Result<Node> {
    Reader::new(home).locate(id)
}

/// The nodes directly under `node`, each with its fields and dependencies.
pub fn children(home: &Path, node: &Node) -> Children {
    Reader::new(home).children(node)
}

/// One machine as the records name it.
struct Machine {
    name: String,
    record: Option<MachineRecord>,
    state: State,
    /// Whether its calls run in this process (`host`/`native`): it has no
    /// worker, and the home holds its Sandboxes' Workspace records.
    here: bool,
}

/// The home's records, read once.
struct Records {
    machines: Vec<Machine>,
    /// Readable Store records, and the names of those that cannot be read.
    stores: Vec<std::result::Result<StoreRecord, String>>,
    sandboxes: Vec<SandboxRecord>,
    unread_sandboxes: Vec<String>,
    /// Each bucket and its provider (null for a record that cannot be read).
    buckets: Vec<(String, Option<String>)>,
}

/// Reads the home's records once and each Sandbox's Workspace list once,
/// for a whole walk (`tree`, `doctor`).
pub struct Reader<'a> {
    home: &'a Path,
    records: OnceLock<Result<Records>>,
    listed: Mutex<BTreeMap<String, WorkspaceList>>,
}

/// What a record that cannot be read is: `broken` `failed`.
fn unreadable() -> State {
    State::broken(Reason::Failed, None)
}

fn not_found(id: &Id) -> SdkRefusal {
    refused(
        "NotFound",
        format!("no {} named {} in this home", id.kind.word(), id.name),
    )
}

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// The fields `fields`, then `state` and its companions.
fn with_state(fields: Vec<(&str, SdkValue)>, state: &State) -> Vec<(String, SdkValue)> {
    let mut all = owned(fields);
    all.extend((state.fields().into_iter()).map(|(key, value)| (key.to_owned(), value)));
    all
}

/// The fields `fields`, of a node whose records give no state.
fn owned(fields: Vec<(&str, SdkValue)>) -> Vec<(String, SdkValue)> {
    (fields.into_iter())
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

/// The machine a sqlite Store's record places it on.
fn placed(record: &StoreRecord) -> Option<String> {
    match record.store_ref() {
        Ok(StoreRef::Sqlite { machine, .. }) => Some(machine.clone()),
        _ => None,
    }
}

fn postgresql(record: &StoreRecord) -> bool {
    matches!(record.kind(), Ok(StoreKind::Postgresql))
}

fn local_residual_bytes(home: &Path, store: &str, kind: &str) -> Option<i64> {
    let path = match kind {
        "partial" => paths::store_file(home, store).with_file_name("store.sqlite.incoming"),
        "store_copy" => paths::store_file(home, store),
        _ => return None,
    };
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| i64::try_from(meta.len()).ok())
}

/// The records under `kind/` of the home that read (`Ok`) and the names of
/// those that cannot (`Err`).
fn records<T>(
    home: &Path,
    kind: &str,
    read: impl Fn(&str) -> Result<Option<T>>,
) -> Result<Vec<std::result::Result<T, String>>> {
    let mut found = Vec::new();
    for name in paths::names(&home.join(kind)).map_err(failed)? {
        match read(&name) {
            Ok(record) => found.extend(record.map(Ok)),
            Err(_) => found.push(Err(name)),
        }
    }
    Ok(found)
}

/// What the records already read say is on machine `name`, as
/// [`inventory::Held`]: its Sandboxes, and for a record with no 2.0 name
/// its sqlite Stores and the old Firecracker records it hosted too.
fn held(
    name: &str,
    record: Option<&MachineRecord>,
    (machines, stores, sandboxes): (&[MachineRecord], &[StoreRecord], &[SandboxRecord]),
) -> inventory::Held {
    let on = sandboxes.iter().filter(|s| s.machine() == name);
    let mut held = inventory::Held {
        sandboxes: on.map(|s| s.name().to_owned()).collect(),
        ..inventory::Held::default()
    };
    if record.is_some_and(MachineRecord::gone) {
        let on = stores.iter().filter(|s| placed(s).as_deref() == Some(name));
        held.stores = on.map(|s| s.name().to_owned()).collect();
        let hosted = machines
            .iter()
            .filter(|m| matches!(m.field("host"), Some(SdkValue::Text(host)) if host == name));
        held.hosted = hosted.map(|m| m.name().to_owned()).collect();
    }
    held
}

impl Records {
    /// Refused only when a folder of the home cannot be listed.
    fn read(home: &Path) -> Result<Self> {
        let stores = records(home, "store", |name| StoreRecord::read(home, name))?;
        let readable: Vec<StoreRecord> = stores.iter().filter_map(|s| s.clone().ok()).collect();
        let mut sandboxes = Vec::new();
        let mut unread_sandboxes = Vec::new();
        for read in records(home, "sandbox", |name| SandboxRecord::read(home, name))? {
            match read {
                Ok(record) => sandboxes.push(record),
                Err(name) => unread_sandboxes.push(name),
            }
        }
        let machine_records = records(home, "machine", |name| MachineRecord::read(home, name))?;
        let unread: BTreeSet<String> = (machine_records.iter())
            .filter_map(|read| read.as_ref().err().cloned())
            .collect();
        let recorded: Vec<MachineRecord> = machine_records.into_iter().flatten().collect();
        let mut names: BTreeSet<String> = recorded.iter().map(|m| m.name().to_owned()).collect();
        names.extend(unread.iter().cloned());
        names.extend(
            layerfs_home::names::BUILT_IN
                .iter()
                .map(|n| (*n).to_owned()),
        );
        names.extend(readable.iter().filter_map(placed));
        names.extend(
            readable
                .iter()
                .filter(|s| postgresql(s))
                .flat_map(|s| s.attached()),
        );
        names.extend(sandboxes.iter().map(|s| s.machine().to_owned()));
        let mut machines = Vec::new();
        for name in names {
            let record = recorded.iter().find(|record| record.name() == name);
            let state = match unread.contains(&name) {
                true => unreadable(),
                false => inventory::machine_state_with(
                    &name,
                    record,
                    held(&name, record, (&recorded, &readable, &sandboxes)).holders(),
                ),
            };
            let here = layerfs_machine::runs_here(home, &name).unwrap_or(false);
            machines.push(Machine {
                record: record.cloned(),
                name,
                state,
                here,
            });
        }
        let mut buckets = Vec::new();
        for bucket in paths::names(&home.join("backup")).map_err(failed)? {
            let provider =
                match layerfs_home::disk::read_record(&paths::bucket_record(home, &bucket)) {
                    Ok(None) => continue,
                    Ok(Some(record)) => record.get_text("provider").map(str::to_owned),
                    Err(_) => None,
                };
            buckets.push((bucket, provider));
        }
        sandboxes.sort_by(|a, b| a.name().cmp(b.name()));
        Ok(Records {
            machines,
            stores,
            sandboxes,
            unread_sandboxes,
            buckets,
        })
    }

    fn machine(&self, name: &str) -> Option<&Machine> {
        self.machines.iter().find(|m| m.name == name)
    }

    fn store(&self, name: &str) -> Option<&std::result::Result<StoreRecord, String>> {
        (self.stores.iter()).find(|s| match s {
            Ok(record) => record.name() == name,
            Err(unread) => unread == name,
        })
    }

    fn sandbox(&self, name: &str) -> Option<&SandboxRecord> {
        self.sandboxes.iter().find(|s| s.name() == name)
    }
}

impl<'a> Reader<'a> {
    /// A reader of `home` that has read nothing yet.
    pub fn new(home: &'a Path) -> Self {
        Reader {
            home,
            records: OnceLock::new(),
            listed: Mutex::new(BTreeMap::new()),
        }
    }

    fn records(&self) -> Result<&Records> {
        (self
            .records
            .get_or_init(|| Records::read(self.home))
            .as_ref())
        .map_err(Clone::clone)
    }

    /// Finds `id` from the home's records (a Workspace on a worker machine
    /// through its worker): its node, `NotFound` when it is absent, or the
    /// refusal of a read that could not be made.
    pub fn locate(&self, id: &Id) -> Result<Node> {
        let records = self.records()?;
        let found = match id.kind {
            Kind::Home => Some(Node::new(Id::home())),
            Kind::Machine => records.machine(&id.name).map(|m| self.machine(m)),
            Kind::Worker => (records.machine(&id.name))
                .filter(|m| !m.here)
                .map(|m| self.worker(m)),
            Kind::Sandbox => match records.sandbox(&id.name) {
                Some(record) => Some(self.sandbox(records, record)),
                None => (records.unread_sandboxes.iter())
                    .find(|name| **name == id.name)
                    .map(|_| Node {
                        fields: with_state(Vec::new(), &unreadable()),
                        ..Node::new(id.clone())
                    }),
            },
            Kind::Daemon => {
                let (sandbox, store) = id.parts().ok_or_else(|| not_found(id))?;
                (records.sandbox(sandbox))
                    .filter(|record| record.stores().iter().any(|s| s == store))
                    .map(|record| self.daemon(records, record, store))
            }
            Kind::Workspace => {
                let (sandbox, name) = id.parts().ok_or_else(|| not_found(id))?;
                match records.sandbox(sandbox) {
                    Some(record) => (self.workspaces(records, record)?.into_iter())
                        .find(|listed| listed.name == name && listed.store.is_some())
                        .map(|listed| self.workspace(sandbox, &listed)),
                    None => None,
                }
            }
            Kind::Store => records
                .store(&id.name)
                .map(|read| self.store(records, read)),
            Kind::StoreReach => return self.reach(id, false),
            Kind::Project => {
                let (store, project) = id.parts().ok_or_else(|| not_found(id))?;
                match records.store(store) {
                    Some(_) => (self.projects(store).unwrap_or_default().iter())
                        .find(|name| *name == project)
                        .map(|name| self.project(store, name)),
                    None => None,
                }
            }
            Kind::Bucket => (records.buckets.iter())
                .find(|(name, _)| *name == id.name)
                .map(|(name, provider)| self.bucket(name, provider)),
        };
        found.ok_or_else(|| not_found(id))
    }

    /// Finds an attached PostgreSQL reach. The caller's own machine is
    /// included only when explicitly requested by `store doctor --machine`.
    pub(crate) fn reach(&self, id: &Id, include_here: bool) -> Result<Node> {
        let (store, machine) = id.parts().ok_or_else(|| not_found(id))?;
        let records = self.records()?;
        match (records.store(store), records.machine(machine)) {
            (Some(Ok(record)), Some(on))
                if (include_here || !on.here)
                    && postgresql(record)
                    && record.is_attached(machine) =>
            {
                Ok(self.store_reach(record, on))
            }
            _ => Err(not_found(id)),
        }
    }

    /// The nodes directly under `node`, ordered by kind, then name. A list
    /// that cannot be read is named in `not_listed`, never an error.
    pub fn children(&self, node: &Node) -> Children {
        let Ok(records) = self.records() else {
            return Children {
                nodes: Vec::new(),
                not_listed: node.id.kind.children().to_vec(),
            };
        };
        let mut children = Children::default();
        let name = node.id.name.as_str();
        match node.id.kind {
            Kind::Home => {
                children
                    .nodes
                    .extend(records.machines.iter().map(|m| self.machine(m)));
                children
                    .nodes
                    .extend(records.stores.iter().map(|s| self.store(records, s)));
                children.nodes.extend(
                    (records.buckets.iter()).map(|(name, provider)| self.bucket(name, provider)),
                );
            }
            Kind::Machine => {
                if let Some(machine) = records.machine(name) {
                    if !machine.here {
                        children.nodes.push(self.worker(machine));
                    }
                    children.nodes.extend(
                        (records.sandboxes.iter())
                            .filter(|s| s.machine() == name)
                            .map(|s| self.sandbox(records, s)),
                    );
                    if !machine.here {
                        children.nodes.extend(
                            (records.stores.iter().flatten())
                                .filter(|s| postgresql(s) && s.is_attached(name))
                                .map(|s| self.store_reach(s, machine)),
                        );
                    }
                }
            }
            Kind::Sandbox => {
                if let Some(record) = records.sandbox(name) {
                    let mut stores = record.stores();
                    stores.sort();
                    stores.dedup();
                    children
                        .nodes
                        .extend((stores.iter()).map(|store| self.daemon(records, record, store)));
                }
            }
            Kind::Daemon => {
                let Some((sandbox, store)) = node.id.parts() else {
                    return children;
                };
                if let Some(record) = records.sandbox(sandbox) {
                    match self.workspaces(records, record) {
                        Ok(listed) => children.nodes.extend(
                            (listed.iter())
                                .filter(|w| w.store.as_deref() == Some(store))
                                .map(|w| self.workspace(sandbox, w)),
                        ),
                        Err(_) => children.not_listed.push(Kind::Workspace),
                    }
                }
            }
            Kind::Store => match self.projects(name) {
                Some(projects) => children
                    .nodes
                    .extend(projects.iter().map(|p| self.project(name, p))),
                None => children.not_listed.push(Kind::Project),
            },
            Kind::Worker | Kind::Workspace | Kind::StoreReach | Kind::Project | Kind::Bucket => {}
        }
        children.nodes.sort_by(|a, b| a.id.cmp(&b.id));
        children
    }

    /// Sandbox `record`'s Workspaces: from the home for a machine whose
    /// calls run here and a Sandbox reached directly; otherwise one inspect
    /// `workspaces` read of its machine's worker, once per Sandbox, never
    /// sent while the Sandbox is blocked (its machine is not ready).
    fn workspaces(&self, records: &Records, record: &SandboxRecord) -> Result<Vec<Listed>> {
        let list = {
            let mut listed = self.listed.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(listed.entry(record.name().to_owned()).or_default())
        };
        list.get_or_init(|| self.read_workspaces(records, record))
            .clone()
    }

    fn read_workspaces(&self, records: &Records, record: &SandboxRecord) -> Result<Vec<Listed>> {
        let name = record.name();
        let machine = records.machine(record.machine());
        let here = machine.is_some_and(|m| m.here);
        let state = match machine {
            Some(machine) => record.status(&machine.state),
            None => State::Ready,
        };
        if here || layerfs_sandbox::route::direct::forwarded(record) {
            match workspaces::read(self.home, name, &|| false) {
                Ok((found, _)) => Ok(found),
                Err(refusal) => Err(refusal),
            }
        } else if let State::Blocked(by) = &state {
            Err(refused(
                "Unavailable",
                format!(
                    "Sandbox {name}'s Workspaces were not asked for: {} {} is {}",
                    by.thing, by.handle, by.reason
                ),
            ))
        } else {
            workspaces::ask(self.home, record.machine(), name)
        }
    }

    /// A Store's project names; none when its folder cannot be read.
    fn projects(&self, store: &str) -> Option<Vec<String>> {
        paths::names(&paths::store_dir(self.home, store).join("project")).ok()
    }

    fn machine(&self, machine: &Machine) -> Node {
        let built_in = layerfs_home::names::built_in_platform(&machine.name);
        let record = machine.record.as_ref();
        let platform = record.map_or(built_in, |record| record.platform_name());
        let size = |key: &str| {
            (record.and_then(|record| record.int(key))).map_or(SdkValue::Null, SdkValue::Int)
        };
        Node {
            fields: with_state(
                vec![
                    ("platform", SdkValue::opt_text(platform)),
                    ("cpus", size("cpus")),
                    ("memory_bytes", size("memory")),
                ],
                &machine.state,
            ),
            ..Node::new(Id::new(Kind::Machine, &machine.name))
        }
    }

    /// A worker machine's worker: `recorded` says whether the machine's
    /// `worker.json` is there (it is while the machine runs).
    fn worker(&self, machine: &Machine) -> Node {
        let recorded = paths::worker_record(self.home, &machine.name).exists();
        Node {
            id: Id::new(Kind::Worker, &machine.name),
            fields: owned(vec![
                ("machine", text(&machine.name)),
                ("recorded", SdkValue::Bool(recorded)),
            ]),
            depends: vec![Id::new(Kind::Machine, &machine.name)],
        }
    }

    fn sandbox(&self, records: &Records, record: &SandboxRecord) -> Node {
        let on = record.machine();
        let machine = records.machine(on);
        let state = match machine {
            Some(machine) => record.status(&machine.state),
            None => record.status(&State::Ready),
        };
        let mut depends = vec![Id::new(Kind::Machine, on)];
        if machine.is_some_and(|m| !m.here) {
            depends.push(Id::new(Kind::Worker, on));
        }
        Node {
            id: Id::new(Kind::Sandbox, record.name()),
            fields: with_state(
                vec![
                    ("machine", text(on)),
                    ("image", SdkValue::opt_text(record.image())),
                ],
                &state,
            ),
            depends,
        }
    }

    /// Sandbox `record`'s daemon of Store `store`. It depends on the
    /// Sandbox and on the Store as seen from the Sandbox's machine: that
    /// machine's `store_reach` for a PostgreSQL Store attached to a machine
    /// whose calls do not run here, else the Store itself.
    fn daemon(&self, records: &Records, record: &SandboxRecord, store: &str) -> Node {
        let sandbox = record.name();
        let on = record.machine();
        let reached = match (records.store(store), records.machine(on)) {
            (Some(Ok(seen)), Some(machine)) => {
                !machine.here && postgresql(seen) && seen.is_attached(on)
            }
            _ => false,
        };
        let seen = match reached {
            true => Id::new(Kind::StoreReach, format!("{store}@{on}")),
            false => Id::new(Kind::Store, store),
        };
        Node {
            id: Id::new(Kind::Daemon, format!("{sandbox}/{store}")),
            fields: owned(vec![("sandbox", text(sandbox)), ("store", text(store))]),
            depends: vec![Id::new(Kind::Sandbox, sandbox), seen],
        }
    }

    fn workspace(&self, sandbox: &str, listed: &Listed) -> Node {
        let store = listed.store.as_deref().unwrap_or_default();
        Node {
            id: Id::new(Kind::Workspace, format!("{sandbox}:{}", listed.name)),
            fields: owned(vec![
                ("sandbox", text(sandbox)),
                ("project", SdkValue::opt_text(listed.project.clone())),
                ("branch", SdkValue::opt_text(listed.branch.clone())),
            ]),
            depends: vec![Id::new(Kind::Daemon, format!("{sandbox}/{store}"))],
        }
    }

    /// A Store: `{ machine (sqlite), engine, machines (PostgreSQL: the
    /// attached machines' names), state.. }`; its state is the Store's one
    /// records-only derivation, a sqlite one's under its machine's state.
    /// A sqlite Store depends on its machine (and its worker); a
    /// PostgreSQL one on nothing.
    fn store(&self, records: &Records, read: &std::result::Result<StoreRecord, String>) -> Node {
        let record = match read {
            Ok(record) => record,
            Err(name) => {
                return Node {
                    fields: with_state(vec![("engine", SdkValue::Null)], &unreadable()),
                    ..Node::new(Id::new(Kind::Store, name))
                }
            }
        };
        let name = record.name();
        let on = placed(record);
        let machine = on.as_deref().and_then(|on| records.machine(on));
        let under = machine.map(|m| &m.state);
        let state = layerfs_store::admin::status::state::recorded_under(record, under)
            .unwrap_or_else(|_| unreadable());
        let engine = record.kind().ok().map(|kind| kind.as_str().to_owned());
        let mut fields = Vec::new();
        let mut depends = Vec::new();
        if let Some(on) = &on {
            fields.push(("machine", text(on)));
            depends.push(Id::new(Kind::Machine, on));
            if machine.is_some_and(|m| !m.here) {
                depends.push(Id::new(Kind::Worker, on));
            }
        }
        fields.push(("engine", SdkValue::opt_text(engine)));
        if postgresql(record) {
            fields.push((
                "machines",
                layerfs_store::backend::postgresql::connect::machines(record, false),
            ));
        }
        let residual = layerfs_store::admin::record::settle::visible(record);
        if !residual.is_empty() {
            let mut total_bytes: Option<i64> = None;
            let last_transfer = record.field("last_transfer");
            let items = residual
                .into_iter()
                .map(|item| {
                    let bytes = item
                        .bytes
                        .or_else(|| {
                            (item.kind == "store_copy")
                                .then_some(last_transfer)
                                .flatten()
                                .and_then(|last| {
                                    (last.get_text("from") == Some(item.on.as_str()))
                                        .then(|| last.get_int("bytes"))
                                        .flatten()
                                })
                        })
                        .or_else(|| {
                            records
                                .machine(&item.on)
                                .is_some_and(|m| m.here)
                                .then(|| local_residual_bytes(self.home, name, &item.kind))
                                .flatten()
                        });
                    if let Some(b) = bytes {
                        total_bytes = Some(total_bytes.unwrap_or(0).saturating_add(b));
                    }
                    SdkValue::map([
                        ("kind", text(&item.kind)),
                        ("machine", text(&item.on)),
                        ("bytes", bytes.map_or(SdkValue::Null, SdkValue::Int)),
                    ])
                })
                .collect();
            fields.push(("residual", SdkValue::List(items)));
            fields.push((
                "residual_bytes",
                total_bytes.map_or(SdkValue::Null, SdkValue::Int),
            ));
        }
        Node {
            id: Id::new(Kind::Store, name),
            fields: with_state(fields, &state),
            depends,
        }
    }

    /// PostgreSQL Store `record` as reached from `machine`: `reached` is
    /// the word of its last recorded reach (`ok`, `failed`, null).
    fn store_reach(&self, record: &StoreRecord, machine: &Machine) -> Node {
        let rows = layerfs_store::backend::postgresql::connect::machines(record, true);
        let reached = match &rows {
            SdkValue::List(rows) => (rows.iter())
                .find(|row| row.get_text("machine") == Some(machine.name.as_str()))
                .and_then(|row| row.get("reached").cloned()),
            _ => None,
        };
        let on = machine.name.as_str();
        let mut depends = vec![Id::new(Kind::Machine, on)];
        if !machine.here {
            depends.push(Id::new(Kind::Worker, on));
        }
        Node {
            id: Id::new(Kind::StoreReach, format!("{}@{on}", record.name())),
            fields: owned(vec![
                ("store", text(record.name())),
                ("machine", text(on)),
                ("reached", reached.unwrap_or_default()),
            ]),
            depends,
        }
    }

    fn project(&self, store: &str, project: &str) -> Node {
        Node {
            id: Id::new(Kind::Project, format!("{store}/{project}")),
            fields: owned(vec![("store", text(store))]),
            depends: vec![Id::new(Kind::Store, store)],
        }
    }

    fn bucket(&self, name: &str, provider: &Option<String>) -> Node {
        Node {
            fields: owned(vec![("provider", SdkValue::opt_text(provider.clone()))]),
            ..Node::new(Id::new(Kind::Bucket, name))
        }
    }
}
