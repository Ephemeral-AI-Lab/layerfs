//! A Sandbox's record, `sandbox/<name>/record.json` (records layout 4,
//! host mode and Sandbox environments): facts and at most one `op` intent
//! (#536 §7.1). A Sandbox is an environment bound to no project: a create
//! claims the name with its machine, the Workspaces each of its daemons
//! holds at most (`workspaces`, K, when the create names one) and an `op`
//! (`sandbox.create`); its success records the backend, kernel route,
//! runtime id, platform, runtime and image and drops the `op` in one write.
//! Each Store's daemon in it is one entry of `daemons`
//! ([`super::DaemonEntry`]), written `starting` before the mount that starts
//! it is sent. A remove records its `op` (`sandbox.remove`) before it stops
//! the runtime. On `native` the side that runs the Sandbox adds what
//! reopens its environment (`environment`) to the same file, and each
//! daemon's record and keys in `daemon/<store>/`. The name is the folder's:
//! one read finds it. A record of layout 3 (one project and one daemon) is
//! refused with a recreate message ([`SandboxRecord::current`]); nothing
//! migrates it.
//! Its state is derived (`crate::status::state`, call surface 2.0); the one part a
//! live read writes is why it is broken (`reason`, with the sentence in
//! `error`) when `sandbox get` found it lost or not answering.
//!
//! The record is typed (layerfs-project#108): each known field has its
//! type, and the codec here ([`SandboxRecord::from_record`],
//! [`SandboxRecord::to_record`]) is the only place it meets a value. A
//! field this build does not know, or one stored as null or another type,
//! is kept as read, and the file's order is kept, so a record read and
//! written back is the same JSON.
use super::daemon::DaemonRecord;
use super::entry::DaemonEntry;
use crate::route::machine::Started;
use layerfs_home::disk::{self, paths, read_record, write_entity};
use layerfs_home::lock::entity::{self, EntityLock};
use layerfs_home::record::fields::{self, Fields};
use layerfs_home::record::intent::{self, Op};
use layerfs_home::reply::outcome::{failed, refused, shell_word, with_fix, with_next};
use layerfs_machine::record::machine::MachineRecord;
use layerfs_protocol::daemon::MountPlace;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Takes Sandbox `name`'s lock, `sandbox/<name>/lock` (#536 §8): it guards
/// the Sandbox's record changes and its Workspace records, taken after the
/// home lock and never held across a worker or daemon call.
pub fn lock(home: &Path, name: &str) -> Result<EntityLock> {
    lock_in(&paths::sandbox_dir(home, name), name)
}

/// [`lock`] of the Sandbox folder `dir` (on `native` the home's, on a
/// machine the worker's own), named `name` in its refusal.
pub fn lock_in(dir: &Path, name: &str) -> Result<EntityLock> {
    let held = format!("Sandbox {name}'s record was being changed by another process");
    entity::take(&dir.join("lock"), entity::WAIT, &held)
}

/// One fresh, ordered Sandbox generation of `home`'s Sandbox `name` on
/// `machine`: it is minted past the generation of a record still under the
/// name and the generation the name's tombstone retired, so a recreated
/// Sandbox compares greater than every earlier one even after the wall clock
/// stepped backwards, and admission can tell a retired generation from the
/// current one. A tombstone names this value, so retiring an old generation
/// never retires a Sandbox recreated under the same name. The floor is best
/// effort: an unreadable earlier record or tombstone adds no floor rather
/// than refusing the create (a tombstone newer than the live record is
/// uncertain, never dead, in admission).
fn generation(home: &Path, name: &str, machine: &str) -> Result<String> {
    let id = disk::opened(home)?.id;
    let previous = SandboxRecord::read(home, name)
        .ok()
        .flatten()
        .and_then(|record| record.generation().map(str::to_owned))
        .unwrap_or_default();
    let retired = super::tombstone::SandboxTombstone::read(home, machine, name)
        .ok()
        .flatten()
        .map(|tombstone| tombstone.generation)
        .unwrap_or_default();
    Ok(layerfs_home::record::token::ordered_token(
        &id,
        "sandbox",
        &[&previous, &retired],
    ))
}

/// The records layout a Sandbox record of this build carries (`layout`):
/// environments bound to no project, one daemon per Store.
pub const LAYOUT: i64 = 4;

/// The fields a Sandbox record knows.
#[derive(Clone, Debug, PartialEq)]
enum Field {
    V(i64),
    Layout(i64),
    Name(String),
    Machine(String),
    Workspaces(i64),
    Daemons(Vec<DaemonEntry>),
    Created(i64),
    Generation(String),
    Op(Op),
    LastOp(SdkValue),
    Id(String),
    Platform(String),
    Runtime(String),
    Image(String),
    Backend(String),
    Route(String),
    RuntimeId(String),
    /// A namespaces Sandbox's own network: `lfs<id12> <address>/31`.
    Network(String),
    Environment(DaemonRecord),
    MachineStopped(bool),
    MachineStopUnknown(bool),
    Reason(String),
    Error(String),
}

impl fields::Field for Field {
    fn decode(name: &str, value: &SdkValue) -> Option<Self> {
        let text = || fields::text(value);
        Some(match name {
            "v" => Self::V(fields::int(value)?),
            "layout" => Self::Layout(fields::int(value)?),
            "name" => Self::Name(text()?),
            "machine" => Self::Machine(text()?),
            "workspaces" => Self::Workspaces(fields::int(value)?),
            "daemons" => Self::Daemons(match value {
                SdkValue::List(items) => items
                    .iter()
                    .map(DaemonEntry::decode)
                    .collect::<Option<_>>()?,
                _ => return None,
            }),
            "created" => Self::Created(fields::int(value)?),
            "generation" => Self::Generation(text()?),
            intent::FIELD => Self::Op(Op::decode(value)?),
            intent::LAST_OP => Self::LastOp(value.clone()),
            "id" => Self::Id(text()?),
            "platform" => Self::Platform(text()?),
            "runtime" => Self::Runtime(text()?),
            "image" => Self::Image(text()?),
            "backend" => Self::Backend(text()?),
            "route" => Self::Route(text()?),
            "runtime_id" => Self::RuntimeId(text()?),
            "network" => Self::Network(text()?),
            "environment" => Self::Environment(DaemonRecord::decode(value)?),
            "machine_stopped" => Self::MachineStopped(match value {
                SdkValue::Bool(v) => *v,
                _ => return None,
            }),
            "machine_stop_unknown" => Self::MachineStopUnknown(match value {
                SdkValue::Bool(v) => *v,
                _ => return None,
            }),
            "reason" => Self::Reason(text()?),
            "error" => Self::Error(text()?),
            _ => return None,
        })
    }

    fn name(&self) -> &'static str {
        match self {
            Self::V(_) => "v",
            Self::Layout(_) => "layout",
            Self::Name(_) => "name",
            Self::Machine(_) => "machine",
            Self::Workspaces(_) => "workspaces",
            Self::Daemons(_) => "daemons",
            Self::Created(_) => "created",
            Self::Generation(_) => "generation",
            Self::Op(_) => intent::FIELD,
            Self::LastOp(_) => intent::LAST_OP,
            Self::Id(_) => "id",
            Self::Platform(_) => "platform",
            Self::Runtime(_) => "runtime",
            Self::Image(_) => "image",
            Self::Backend(_) => "backend",
            Self::Route(_) => "route",
            Self::RuntimeId(_) => "runtime_id",
            Self::Network(_) => "network",
            Self::Environment(_) => "environment",
            Self::MachineStopped(_) => "machine_stopped",
            Self::MachineStopUnknown(_) => "machine_stop_unknown",
            Self::Reason(_) => "reason",
            Self::Error(_) => "error",
        }
    }

    fn encode(&self) -> SdkValue {
        match self {
            Self::V(n) | Self::Layout(n) | Self::Workspaces(n) | Self::Created(n) => {
                SdkValue::Int(*n)
            }
            Self::Op(op) => op.to_record().clone(),
            Self::LastOp(last) => last.clone(),
            Self::Daemons(daemons) => {
                SdkValue::List(daemons.iter().map(DaemonEntry::to_record).collect())
            }
            Self::Environment(environment) => environment.to_record(),
            Self::MachineStopped(v) | Self::MachineStopUnknown(v) => SdkValue::Bool(*v),
            Self::Name(text)
            | Self::Machine(text)
            | Self::Generation(text)
            | Self::Id(text)
            | Self::Platform(text)
            | Self::Runtime(text)
            | Self::Image(text)
            | Self::Backend(text)
            | Self::Route(text)
            | Self::RuntimeId(text)
            | Self::Network(text)
            | Self::Reason(text)
            | Self::Error(text) => SdkValue::text(text),
        }
    }
}

/// One Sandbox's record as read.
#[derive(Clone, Debug)]
pub struct SandboxRecord {
    name: String,
    fields: Fields<Field>,
}

impl SandboxRecord {
    /// Sandbox `name`'s record `value` (the record codec's read).
    pub fn from_record(name: &str, value: SdkValue) -> Self {
        Self {
            name: name.to_owned(),
            fields: Fields::decode(&value),
        }
    }

    /// Sandbox `name`'s record, if it has one.
    pub fn read(home: &Path, name: &str) -> Result<Option<Self>> {
        Self::read_in(&paths::sandbox_dir(home, name), name)
    }

    /// The record in Sandbox folder `dir` (on `native` the home's, on a
    /// machine the worker's own), if it has one.
    pub fn read_in(dir: &Path, name: &str) -> Result<Option<Self>> {
        let path = dir.join("record.json");
        Ok(read_record(&path)?.map(|value| Self::from_record(name, value)))
    }

    /// The record a create claims the name with in `home`: this layout,
    /// the machine, the Workspaces each daemon holds at most when the
    /// create names it, now, this create's generation and its intent `op`.
    pub fn creating(
        home: &Path,
        name: &str,
        machine: &str,
        workspaces: Option<u32>,
        op: &Op,
    ) -> Result<Self> {
        let mut known = vec![
            Field::Layout(LAYOUT),
            Field::Name(name.to_owned()),
            Field::Machine(machine.to_owned()),
        ];
        known.extend(workspaces.map(|k| Field::Workspaces(i64::from(k))));
        known.extend([
            Field::Created(disk::now_ms()),
            Field::Generation(generation(home, name, machine)?),
            Field::Op(op.clone()),
        ]);
        Ok(Self {
            name: name.to_owned(),
            fields: Fields::of(known),
        })
    }

    /// The record of a started Sandbox: what its create answered
    /// (`started`), with its intent dropped.
    pub fn started(mut self, started: &Started) -> Self {
        self.fields.remove(intent::FIELD);
        for (field, value) in [
            ("id", &started.sandbox),
            ("platform", &started.platform),
            ("runtime", &started.runtime),
            ("image", &started.image),
            ("backend", &started.runtime),
            ("route", &started.route),
            ("runtime_id", &started.runtime_id),
        ] {
            self.fields.put(field, SdkValue::opt_text(value.clone()));
        }
        if let Some(network) = &started.network {
            self.fields.put("network", SdkValue::text(network));
        }
        self
    }

    /// What the side that runs a Sandbox records once its environment
    /// started (on `native`, in the home's record): this layout, its name,
    /// backend, kernel route and runtime id (`facts`) and what reopens it
    /// (`environment`), the record's other fields kept.
    pub fn with_start(mut self, facts: [String; 3], environment: DaemonRecord) -> Self {
        let [backend, route, runtime_id] = facts;
        for field in [
            Field::Layout(LAYOUT),
            Field::Name(self.name.clone()),
            Field::Backend(backend),
            Field::Route(route),
            Field::RuntimeId(runtime_id),
            Field::Environment(environment),
        ] {
            self.fields.set(field);
        }
        self
    }

    /// The record naming the machine it runs on and the generation its
    /// caller's home minted: what a worker's own record of it keeps.
    pub fn with_place(mut self, machine: &str, generation: &str) -> Self {
        self.fields.set(Field::Machine(machine.to_owned()));
        self.fields.set(Field::Generation(generation.to_owned()));
        self
    }

    /// The record naming no machine or generation: a worker's own record
    /// whose caller sent no place keeps none an earlier one left.
    pub fn without_place(mut self) -> Self {
        self.fields.remove("machine");
        self.fields.remove("generation");
        self
    }

    /// The intent the record holds, if any.
    pub fn op(&self) -> Option<Op> {
        self.fields
            .get(|field| match field {
                Field::Op(op) => Some(op),
                _ => None,
            })
            .cloned()
    }

    /// The last settled or cooperatively stopped operation summary, if any.
    pub fn last_op(&self) -> Option<&SdkValue> {
        self.fields.get(|field| match field {
            Field::LastOp(last) => Some(last),
            _ => None,
        })
    }

    /// The record holding intent `op`.
    pub fn with_op(mut self, op: &Op) -> Self {
        self.fields.set(Field::Op(op.clone()));
        self
    }

    /// The record with no intent.
    pub fn without_op(mut self) -> Self {
        self.fields.remove(intent::FIELD);
        self
    }

    /// The record with `op` settled into `last_op` and active `op` removed.
    pub fn with_last_op(mut self, op: &Op, outcome: &str, at_ms: i64) -> Self {
        self.fields.remove(intent::FIELD);
        self.fields.set(Field::LastOp(op.last_op(outcome, at_ms)));
        self
    }

    pub(crate) fn with_last_op_value(mut self, last: SdkValue) -> Self {
        self.fields.set(Field::LastOp(last));
        self
    }

    /// Whether it is a record of this layout ([`LAYOUT`]): one of layout 3
    /// (a project and its one daemon) is refused with a recreate message
    /// (`crate::record::reopen::layout_3`), never migrated.
    pub fn current(&self) -> bool {
        self.fields.get(|f| match f {
            Field::Layout(n) => Some(*n),
            _ => None,
        }) == Some(LAYOUT)
    }

    /// The Workspaces each of its daemons holds at most, when its create
    /// named it (`--workspaces`).
    pub fn workspaces(&self) -> Option<u32> {
        self.fields
            .get(|f| match f {
                Field::Workspaces(n) => Some(*n),
                _ => None,
            })
            .and_then(|n| u32::try_from(n).ok())
    }

    /// Updates or removes the recorded daemon `workspaces` limit.
    pub fn with_workspaces(mut self, workspaces: Option<u32>) -> Self {
        match workspaces {
            Some(k) => self.fields.set(Field::Workspaces(i64::from(k))),
            None => self.fields.remove("workspaces"),
        }
        self
    }

    /// Its daemons, one per Store, as its home records them.
    pub fn daemons(&self) -> Vec<DaemonEntry> {
        self.fields
            .get(|f| match f {
                Field::Daemons(daemons) => Some(daemons.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// The entry of its daemon of Store `store`, if it records one.
    pub fn daemon_of(&self, store: &str) -> Option<DaemonEntry> {
        (self.daemons().into_iter()).find(|entry| entry.store() == Some(store))
    }

    /// The record with `entry` as its daemon of that entry's Store, in place
    /// of one it had, or last.
    pub fn with_daemon_entry(mut self, entry: DaemonEntry) -> Self {
        let mut daemons = self.daemons();
        match (daemons.iter_mut()).find(|known| known.store() == entry.store()) {
            Some(known) => *known = entry,
            None => daemons.push(entry),
        }
        self.fields.set(Field::Daemons(daemons));
        self
    }

    /// The record after a mount of Store `store` answered (D6), or `None`
    /// when it stays as it is: `runs` says a daemon of that Store runs in
    /// the Sandbox (the mount succeeded, or was refused after placement),
    /// `Some(false)` that the mount was refused before any daemon started,
    /// `None` that its outcome is unknown; `added` that this mount wrote
    /// the entry `starting`. A daemon that runs is recorded `started`, and
    /// recorded anew (holding at most `workspaces`) when its entry is gone:
    /// another mount that wrote it may have been refused and dropped it
    /// meanwhile, and the Store must still read as in use. Only the mount
    /// that added a `starting` entry drops it on a refusal.
    pub fn after_mount(
        self,
        store: &str,
        workspaces: u32,
        (runs, added): (Option<bool>, bool),
    ) -> Option<Self> {
        match (runs, self.daemon_of(store)) {
            (Some(true), Some(entry)) if entry.is_starting() => {
                Some(self.with_daemon_entry(entry.started()))
            }
            (Some(true), None) => {
                let entry = DaemonEntry::starting(store, workspaces).started();
                Some(self.with_daemon_entry(entry))
            }
            (Some(false), Some(entry)) if added && entry.is_starting() => {
                Some(self.without_daemon(store))
            }
            _ => None,
        }
    }

    /// The record without its daemon of Store `store`.
    pub fn without_daemon(mut self, store: &str) -> Self {
        let daemons = (self.daemons().into_iter())
            .filter(|entry| entry.store() != Some(store))
            .collect();
        self.fields.set(Field::Daemons(daemons));
        self
    }

    /// The Stores its daemons serve, as its home records them.
    pub fn stores(&self) -> Vec<String> {
        (self.daemons().iter())
            .filter_map(|entry| entry.store().map(str::to_owned))
            .collect()
    }

    /// The record of a Sandbox whose runtime ended: its `id` null, so
    /// layout 3 derives `gone` (#536 H10).
    pub fn ended(mut self) -> Self {
        self.fields.put("id", SdkValue::Null);
        self
    }

    /// Refuses a new operation on this Sandbox while a live owner holds it
    /// (`Busy`), or while an incomplete `sandbox.create` left no runtime
    /// (`Unavailable` naming create takeover or remove). A dead
    /// `sandbox.remove` intent never blocks and settles on the next write.
    pub fn free(&self) -> Result<()> {
        let Some(op) = self.op() else {
            return Ok(());
        };
        let name = &self.name;
        if op.owner_alive() {
            let Err(refusal) = op.blocks("sandbox", name, "sandbox get", "sandbox remove") else {
                return Ok(());
            };
            return Err(with_next(refusal, "op", op.shown()));
        }
        if op.name() == "sandbox.create" {
            return Err(incomplete_create_refusal(name, Some(op.phase())));
        }
        Ok(())
    }

    /// The Sandbox's folder in the home.
    pub fn dir(&self, home: &Path) -> PathBuf {
        paths::sandbox_dir(home, &self.name)
    }

    /// Writes the record into its folder under `home`, with its version.
    pub fn write(&self, home: &Path) -> Result<()> {
        self.write_in(&self.dir(home))
    }

    /// Writes the record into Sandbox folder `dir`, with its version.
    pub fn write_in(&self, dir: &Path) -> Result<()> {
        write_entity(&dir.join("record.json"), &self.to_record())
    }

    /// The Sandbox's name (its folder's).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// One text field, as recorded.
    fn text(&self, pick: fn(&Field) -> Option<&String>) -> Option<&str> {
        self.fields.get(pick).map(String::as_str)
    }

    /// The machine it runs on, as recorded.
    pub fn machine(&self) -> &str {
        self.text(|f| match f {
            Field::Machine(text) => Some(text),
            _ => None,
        })
        .unwrap_or("")
    }

    /// The generation its create assigned: a Sandbox tombstone names this
    /// value, so a Sandbox recreated under the same name is not retired by
    /// the old generation's tombstone.
    pub fn generation(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Generation(text) => Some(text),
            _ => None,
        })
    }

    /// Its id once started: the name its machine knows it by.
    pub fn id(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Id(text) => Some(text),
            _ => None,
        })
    }

    /// Whether its runtime started and has not ended, as the home's record
    /// says it: the record names it by `id` once its create answered, and
    /// an ended runtime leaves that `id` null ([`Self::ended`]). A home
    /// record with a `runtime_id` and no `id` is a create still pending or
    /// one that died before it answered (on `native` the start writes the
    /// home's own record first): it has none.
    pub fn has_runtime(&self) -> bool {
        self.id().is_some()
    }

    /// [`Self::has_runtime`] of a worker's own record of a Sandbox it
    /// started, read under the worker's root: the side that runs it writes
    /// that record with [`Self::with_start`], which names its `runtime_id`
    /// and no `id` at all, so a `runtime_id` counts while `id` was never
    /// written (one that `ended()` wrote, `id: null`, still has none).
    pub fn has_runtime_in_worker(&self) -> bool {
        self.has_runtime() || (self.fields.kept("id").is_none() && self.runtime_id().is_some())
    }

    /// The image it runs, as recorded.
    pub fn image(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Image(text) => Some(text),
            _ => None,
        })
    }

    /// The platform it names (#529), as recorded.
    pub fn platform(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Platform(text) => Some(text),
            _ => None,
        })
    }

    /// Its runtime, as recorded.
    pub fn runtime(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Runtime(text) => Some(text),
            _ => None,
        })
    }

    /// Its backend, as recorded.
    pub fn backend(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Backend(text) => Some(text),
            _ => None,
        })
    }

    /// Its kernel route (`fuse`, `nfs`), as recorded.
    pub fn route(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Route(text) => Some(text),
            _ => None,
        })
    }

    /// Its runtime identity, as recorded.
    pub fn runtime_id(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::RuntimeId(text) => Some(text),
            _ => None,
        })
    }

    /// A namespaces Sandbox's own network, as recorded: its host end and
    /// its commands' address, `lfs<id12> <address>/31`.
    pub fn network(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Network(text) => Some(text),
            _ => None,
        })
    }

    /// When its create claimed the name, in milliseconds since 1970.
    pub fn created_ms(&self) -> Option<i64> {
        self.fields.get(|f| match f {
            Field::Created(ms) => Some(*ms),
            _ => None,
        })
    }

    /// Why a live read found it broken (`lost`, `not_answering`), as recorded.
    pub fn reason_word(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Reason(text) => Some(text),
            _ => None,
        })
    }

    /// The sentence behind its recorded `reason`.
    pub fn error(&self) -> Option<&str> {
        self.text(|f| match f {
            Field::Error(text) => Some(text),
            _ => None,
        })
    }

    /// The record as a live read found it: broken for `reason` (a word)
    /// with the sentence behind it, or, with none, not broken.
    pub fn observed_as(mut self, broken: Option<(&str, &str)>) -> Self {
        match broken {
            Some((reason, error)) => {
                self.fields.set(Field::Reason(reason.to_owned()));
                self.fields.set(Field::Error(error.to_owned()));
            }
            None => {
                self.fields.remove("reason");
                self.fields.remove("error");
            }
        }
        self
    }

    /// What reopens its environment, when its record keeps that
    /// (`environment`, written by the side that runs it).
    pub fn environment(&self) -> Option<&DaemonRecord> {
        self.fields.get(|f| match f {
            Field::Environment(environment) => Some(environment),
            _ => None,
        })
    }

    /// [`Self::environment`]: what reopens the Sandbox's runtime (records
    /// layout 4: its environment; each daemon has its own record).
    pub fn daemon(&self) -> Option<&DaemonRecord> {
        self.environment()
    }

    /// The one daemon a layout 3 record named (`daemon`), kept as read:
    /// such a record is refused with a recreate message, never migrated.
    pub fn layout_3_daemon(&self) -> Option<DaemonRecord> {
        (self.fields.kept("daemon")).and_then(DaemonRecord::decode)
    }

    /// Whether it is a started record of an earlier layout (3): neither
    /// this layout nor a create's claim, but a runtime id or a daemon.
    pub fn outdated(&self) -> bool {
        !self.current() && (self.id().is_some() || self.layout_3_daemon().is_some())
    }

    /// The container of a Sandbox recorded under the retired docker
    /// backend (D-8, layerfs-project#111): `backend` or `runtime` `docker`,
    /// or a started Sandbox of the docker machine with no `runtime`:
    /// `Some` with the name its daemon record keeps, which is `None` when
    /// it keeps none (this build computes no older name). `None` for every
    /// other record.
    pub fn retired_container(&self) -> Option<Option<String>> {
        if !self.retired() {
            return None;
        }
        // a docker record is of layout 3, which named its runtime `daemon`
        let kept = (self.fields.kept("daemon"))
            .and_then(DaemonRecord::decode)
            .and_then(|daemon| daemon.name().map(str::to_owned));
        Some(kept)
    }

    /// Whether it was recorded under the retired docker backend (D-8): see
    /// [`Self::retired_container`].
    pub fn retired(&self) -> bool {
        let runtime = self.runtime();
        runtime == Some("docker")
            || self.backend() == Some("docker")
            || (runtime.is_none() && self.machine() == "docker" && self.id().is_some())
    }

    /// Whether a provider-confirmed crash stop ended this exact runtime.
    pub fn machine_stopped(&self) -> bool {
        self.fields
            .get(|f| match f {
                Field::MachineStopped(v) => Some(*v),
                _ => None,
            })
            .unwrap_or(false)
    }

    /// Record a confirmed stop, or an uncertain attempted stop, symmetrically.
    pub fn with_machine_stop(mut self, stopped: bool) -> Self {
        self.fields.set(Field::MachineStopped(stopped));
        self.fields.set(Field::MachineStopUnknown(!stopped));
        self
    }

    /// Whether a stop of its machine was attempted and its outcome is not
    /// known.
    pub fn machine_stop_unknown(&self) -> bool {
        self.fields
            .get(|f| match f {
                Field::MachineStopUnknown(v) => Some(*v),
                _ => None,
            })
            .unwrap_or(false)
    }

    /// The record as written (the record codec's write).
    pub fn to_record(&self) -> SdkValue {
        self.fields.encode()
    }
}

/// The place a mount of Sandbox `name` records: the record in `directory`
/// names the machine it runs on and the generation its create minted (a
/// worker's own record keeps the values its caller sent with the create),
/// and the machine record under the same `home` names that machine's current
/// ordered incarnation (a worker's root keeps no machine record, so its
/// mounts carry no incarnation). A record this side cannot read supplies no
/// authority (no proof, never death): the names alone, and admission falls
/// back to the owner evidence.
pub fn mount_place(home: &Path, directory: &Path, name: &str) -> Result<MountPlace> {
    let record = SandboxRecord::read_in(directory, name)?;
    let machine = record.as_ref().map(|record| record.machine().to_owned());
    let generation = record
        .as_ref()
        .and_then(|record| record.generation().map(str::to_owned));
    let incarnation = machine.as_deref().and_then(|machine| {
        MachineRecord::read(home, machine)
            .ok()
            .flatten()
            .and_then(|record| record.incarnation().map(str::to_owned))
    });
    Ok(MountPlace::new(Some(name), machine.as_deref())
        .with_generation(generation.as_deref())
        .with_machine_incarnation(incarnation.as_deref()))
}

/// Every Sandbox record, by name.
pub fn sandboxes(home: &Path) -> Result<Vec<SandboxRecord>> {
    let mut found = Vec::new();
    for name in paths::names(&home.join("sandbox")).map_err(failed)? {
        found.extend(SandboxRecord::read(home, &name)?);
    }
    Ok(found)
}

/// The Sandbox named `name`: one read of `sandbox/<name>/record.json`.
pub fn sandbox(home: &Path, name: &str) -> Result<Option<SandboxRecord>> {
    SandboxRecord::read(home, name)
}

/// Refusal returned when a Sandbox has no started runtime (e.g. a dead,
/// uncertain or cooperatively stopped `sandbox.create`), pointing to takeover
/// or removal instead of `Unresolved`.
pub fn incomplete_create_refusal(name: &str, phase: Option<&str>) -> SdkRefusal {
    let word = shell_word(name);
    let message = match phase {
        Some(phase) => format!(
            "Sandbox {name}'s create stopped in phase {phase}; \
             `layerfs sandbox create {word}` takes it over or `layerfs sandbox remove {word}` removes it"
        ),
        None => format!(
            "Sandbox {name} has no runtime: `layerfs sandbox create {word}` creates it \
             or `layerfs sandbox remove {word}` removes it"
        ),
    };
    with_fix(
        refused("Unavailable", message),
        format!("layerfs sandbox create {word} # or remove: layerfs sandbox remove {word}"),
    )
}
