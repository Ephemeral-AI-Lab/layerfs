//! Forward settlement for `project.init` across Local SQLite, Worker SQLite, and PostgreSQL (#225 Step 7):
//! resolves half-initialized or interrupted projects strictly inside write and maintenance calls using
//! Store truth (R1/R2/R6), while leaving read calls (`get`/`list`) untouched (R4). A dead Init `op`
//! is settled by the settle core (`layerfs_home::record::settle`): decided once from the Store's
//! truth with no lock held, written once under the home's lock only if the entry did not change.
use crate::admin::open::args::OpenArgs;
use crate::admin::open::lease;
use crate::admin::open::service::with_service;
use crate::admin::record::identity::{identity_in, Kind as StoreIdentityKind};
use crate::admin::record::settle::{discard_init_staged_copy, record_init_staged};
use crate::admin::record::store::{StoreKind, StoreRecord, StoreRef};
use crate::admin::route::executor::{self, Executor};
use crate::data::project::frame::{SettleFrame, StageFrame, StageStep};
use crate::data::project::init::staged;
use crate::data::project::record::{
    discovery,
    intent::{self, INIT},
    project::ProjectRecord,
    restored::{complete, projects_in_diagnostic, sqlite_rebuilt_from_found, Restored},
};
use layerfs_history::{
    BranchId, BranchSnapshot, ForkRequest, ForkSource, HistoryError, HistoryName, LayerStackRecord,
    NamedSnapshot,
};
use layerfs_home::disk::{self, paths};
use layerfs_home::lock::entity::EntityLock;
use layerfs_home::lock::home as home_lock;
use layerfs_home::record::intent::{Op, FIELD};
use layerfs_home::record::settle::{self as core, Decision, Hold, Reach};
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use layerfs_store_service::lookup;
use layerfs_store_service::store::Store;
use std::cell::Cell;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// Outcome of forward-settling one project entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettleOutcome {
    /// Entry was already complete, absent, corrupt/unreadable, or held by a non-init op.
    Unchanged,
    /// Store held no active stack for the project; dead `init` entry removed cleanly
    /// (recording any staged copy as `init_staged` leftover).
    RemovedEntry,
    /// Project was settled from Store truth (`main` forked if missing; record completed without `op`).
    Settled { forked_main: bool },
}

/// Snapshot returned when checking/settling a project directly in the Store for `project.init`.
#[derive(Clone, Debug)]
pub(crate) struct ProjectTruth {
    pub stack: SdkValue,
    pub commit: SdkValue,
    pub root: SdkValue,
    pub created: Option<i64>,
    pub mutated: bool,
    pub manifest: Option<SdkValue>,
    pub installed: Option<SdkValue>,
    pub staged_discarded: bool,
}

enum Truth {
    Absent {
        staged_discarded: bool,
    },
    Ready(ProjectTruth),
    /// The worker's Init still reads its copy: it still runs (B1).
    Held,
}

/// Whether the entry needs settling: a dead Init `op`, or (SQLite) a record
/// with a stack that is not complete and no `op` (a lost record write).
/// Another call's live Init is `Busy`.
fn needs_settle(store: &StoreRecord, rec: &ProjectRecord) -> Result<bool> {
    if let Some(op) = rec.op() {
        if op.name() != INIT {
            return Ok(false);
        }
        if op.owner_alive() {
            return Err(refused(
                "Busy",
                format!(
                    "project {}/{} is running {}",
                    store.name(),
                    rec.name(),
                    op.word()
                ),
            ));
        }
        return Ok(true);
    }
    match store.kind()? {
        StoreKind::Sqlite => Ok(rec.stack().is_some() && !complete(rec)),
        StoreKind::Postgresql => Ok(false),
    }
}

/// Project `store`/`name` as the settle core's entity. Its record lives
/// under the home's lock; deciding reads the Store's own list, so only
/// write and maintenance calls reach it (R4).
struct Project<'a> {
    home: &'a Path,
    store: &'a StoreRecord,
    name: &'a str,
    /// What the write did, for [`SettleOutcome`].
    done: Cell<Option<SettleOutcome>>,
}

/// What the Store's truth asks of the entry; `staged` is the Init's copy
/// on a machine that is still there and must be recorded `init_staged`.
enum Change {
    /// The Store has no such project: the entry goes.
    Remove { staged: Option<(String, String)> },
    /// The Store has it: the record is completed from the Store.
    Complete {
        truth: ProjectTruth,
        staged: Option<(String, String)>,
    },
}

impl Project<'_> {
    fn label(&self) -> String {
        format!("{}/{}", self.store.name(), self.name)
    }

    /// Records the Init's copy that was not discarded; a failure is the
    /// call's, and the entry stays for the next call (S4).
    fn record_staged(&self, op: &Op, staged: &Option<(String, String)>) -> Result<()> {
        match staged {
            Some((machine, copy)) => record_init_staged(
                self.home,
                self.store.name(),
                machine,
                op.id(),
                disk::now_ms(),
                self.name,
                copy,
            ),
            None => Ok(()),
        }
    }
}

impl core::Entity for Project<'_> {
    type Record = ProjectRecord;
    type Change = Change;

    fn home(&self) -> &Path {
        self.home
    }

    fn read(&self) -> Result<Option<ProjectRecord>> {
        // an unreadable entry is not settled here
        Ok(ProjectRecord::read(self.home, self.store.name(), self.name)
            .ok()
            .flatten())
    }

    fn op(&self, record: &ProjectRecord) -> Option<Op> {
        record.op().filter(|op| op.name() == INIT)
    }

    fn same(&self, decided: &ProjectRecord, now: &ProjectRecord) -> bool {
        decided.to_record() == now.to_record()
    }

    fn hold(&self, _op: &Op) -> Hold {
        Hold::Home
    }

    fn lock(&self, _stop: Option<&AtomicBool>) -> Result<EntityLock> {
        Err(refused(
            "Failed",
            "a project entry is held by the home's lock only",
        ))
    }

    fn decide(&self, record: &ProjectRecord, op: &Op, reach: Reach) -> Result<Decision<Change>> {
        if reach == Reach::Records {
            let why = "its Store's list was not read";
            return Ok(Decision::CannotTell(core::busy(
                "project",
                &self.label(),
                op,
                why,
            )));
        }
        let store = self.store.name();
        let staged = (op.args().get_text("machine"))
            .zip(op.args().get_text("copy"))
            .map(|(machine, copy)| (machine.to_owned(), copy.to_owned()));
        let truth = resolve_truth(
            self.home,
            store,
            self.name,
            self.store,
            Some(record),
            Some(op),
        )?;
        Ok(match truth {
            Truth::Held => Decision::Live(core::busy(
                "project",
                &self.label(),
                op,
                "its Init still reads its copy on the machine",
            )),
            Truth::Absent { staged_discarded } => Decision::Before(Change::Remove {
                staged: staged.filter(|_| !staged_discarded),
            }),
            Truth::Ready(truth) => {
                // the copy is no longer needed: discarded now, or recorded
                let staged = staged.filter(|(machine, copy)| {
                    !truth.staged_discarded
                        && discard_init_staged_copy(self.home, store, self.name, machine, copy)
                            .is_err()
                });
                Decision::After(Change::Complete { truth, staged })
            }
        })
    }

    fn apply(&self, now: ProjectRecord, op: &Op, change: Change) -> Result<ProjectRecord> {
        match change {
            Change::Remove { staged } => {
                self.record_staged(op, &staged)?;
                intent::remove_entry(self.home, self.store.name(), self.name)?;
                self.done.set(Some(SettleOutcome::RemovedEntry));
                Ok(now)
            }
            Change::Complete { truth, staged } => {
                self.record_staged(op, &staged)?;
                let forked_main = truth.mutated;
                let updated = completed(now, self.name, truth, Some(op));
                updated.write(self.home)?;
                self.done.set(Some(SettleOutcome::Settled { forked_main }));
                Ok(updated)
            }
        }
    }
}

/// `current` completed from the Store's `truth`, without an `op`; a record
/// with no folder takes the Init's.
fn completed(
    current: ProjectRecord,
    name: &str,
    truth: ProjectTruth,
    op: Option<&Op>,
) -> ProjectRecord {
    let folder = current.field("folder").cloned().or_else(|| {
        op.and_then(|op| op.args().get("folder").cloned())
            .filter(|v| !matches!(v, SdkValue::Null))
    });
    let mut updated = current
        .without(FIELD)
        .with("name", SdkValue::text(name))
        .with("stack", truth.stack);
    if updated.created().is_none() {
        updated = match truth.created {
            Some(ms) => updated.with("created", SdkValue::Int(ms)),
            None => updated.created_now(),
        };
    }
    if let Some(manifest) = truth.manifest {
        updated = updated.with("manifest", manifest);
    }
    if let Some(installed) = truth.installed {
        updated = updated.with("installed", installed);
    }
    if let Some(folder) = folder {
        updated = updated.with("folder", folder);
    }
    updated
}

/// Finds active stack `name` and forks `"main"` from `stack.head_layer` if `"main"` does not exist yet.
fn ensure_main_branch(store: &Arc<Store>, name: &str) -> Result<Option<(LayerStackRecord, bool)>> {
    let stacks = store
        .published(layerfs_project::store::projects)
        .map_err(lookup::published)?;
    let Some(stack) = stacks.into_iter().find(|s| s.name.as_str() == name) else {
        return Ok(None);
    };
    let main_name =
        HistoryName::new(layerfs_store_service::history::branch::MAIN).map_err(lookup::history)?;
    let snap = store
        .published(|h| h.branch_snapshot_named(&stack.name, &main_name))
        .map_err(lookup::published)?;
    if matches!(snap, NamedSnapshot::Found(_)) {
        return Ok(Some((stack, false)));
    }
    let mut forked = false;
    match store.history().fork(&ForkRequest {
        stack: stack.id,
        branch: BranchId::named(stack.id, &main_name),
        name: main_name,
        source: ForkSource::Layer(stack.head_layer),
    }) {
        Ok(_) => forked = true,
        Err(HistoryError::NameTaken(_)) => {}
        Err(err) => return Err(lookup::history(err)),
    }
    Ok(Some((stack, forked)))
}

fn snapshot_for_name(store: &Arc<Store>, name: &str) -> Result<BranchSnapshot> {
    let project_name = HistoryName::new(name).map_err(lookup::history)?;
    let main_name =
        HistoryName::new(layerfs_store_service::history::branch::MAIN).map_err(lookup::history)?;
    match store
        .published(|h| h.branch_snapshot_named(&project_name, &main_name))
        .map_err(lookup::published)?
    {
        NamedSnapshot::Found(snap) => Ok(*snap),
        NamedSnapshot::NoBranch | NamedSnapshot::NoStack => Err(refused(
            "Failed",
            format!("project {name} has no `main` Branch after settling"),
        )),
    }
}

fn sdk_int(value: &SdkValue) -> Option<i64> {
    match value {
        SdkValue::Int(i) => Some(*i),
        _ => None,
    }
}

fn sdk_bool(value: Option<&SdkValue>) -> bool {
    matches!(value, Some(SdkValue::Bool(true)))
}

fn commit_and_root(snap: &BranchSnapshot) -> (SdkValue, SdkValue) {
    let commit = match snap.branch.head_commit {
        Some(id) => hex(id.as_slice()),
        None => hex(snap.branch.base_layer.as_slice()),
    };
    let root = hex(snap.effective_root.as_bytes());
    (SdkValue::Text(commit), SdkValue::Text(root))
}

fn local_sqlite_truth(
    home: &Path,
    store: &str,
    name: &str,
    record: &StoreRecord,
    existing: Option<&ProjectRecord>,
) -> Result<Truth> {
    let open = OpenArgs::of_record(home, store, record)?;
    let store_file = paths::store_file(home, store);
    let id = identity_in(record)?;
    if id.kind != StoreIdentityKind::Sqlite {
        return Err(refused(
            "InvalidInput",
            format!("Store {store} is not sqlite"),
        ));
    }
    if !store_file.is_file() {
        return Err(refused(
            "NoStore",
            format!("no installed Store at {}", store_file.display()),
        ));
    }
    let (mut found, mut sqlite_version) = projects_in_diagnostic(&store_file, &id)?;
    let Some(item) = found.iter().find(|f| f.name == name) else {
        return Ok(Truth::Absent {
            staged_discarded: false,
        });
    };
    let mut mutated = false;
    if item.main.is_none() {
        let Some((stack, forked)) =
            with_service(&open, |service| ensure_main_branch(&service.store, name))?
        else {
            return Ok(Truth::Absent {
                staged_discarded: false,
            });
        };
        let _ = stack;
        mutated = forked;
        (found, sqlite_version) = projects_in_diagnostic(&store_file, &id)?;
    }
    let Some(item) = found.into_iter().find(|f| f.name == name) else {
        return Ok(Truth::Absent {
            staged_discarded: false,
        });
    };
    let restored = Restored {
        identity: id,
        file: store_file,
        sqlite: sqlite_version,
    };
    let Some(rebuilt) = sqlite_rebuilt_from_found(store, &restored, &item, existing.cloned())?
    else {
        return Ok(Truth::Absent {
            staged_discarded: false,
        });
    };
    let (commit, root) = with_service(&open, |service| {
        let snap = snapshot_for_name(&service.store, name)?;
        Ok(commit_and_root(&snap))
    })?;
    Ok(Truth::Ready(ProjectTruth {
        stack: item.stack,
        commit,
        root,
        created: rebuilt.created().and_then(sdk_int),
        mutated,
        manifest: rebuilt.field("manifest").cloned(),
        installed: rebuilt.field("installed").cloned(),
        staged_discarded: false,
    }))
}

fn postgres_truth(home: &Path, store: &str, name: &str, record: &StoreRecord) -> Result<Truth> {
    let open = OpenArgs::of_record(home, store, record)?;
    with_service(&open, |service| {
        let Some((stack, mutated)) = ensure_main_branch(&service.store, name)? else {
            return Ok(Truth::Absent {
                staged_discarded: false,
            });
        };
        let snap = snapshot_for_name(&service.store, stack.name.as_str())?;
        let (commit, root) = commit_and_root(&snap);
        Ok(Truth::Ready(ProjectTruth {
            stack: SdkValue::text(hex(stack.id.as_slice())),
            commit,
            root,
            created: None,
            mutated,
            manifest: None,
            installed: None,
            staged_discarded: false,
        }))
    })
}

fn worker_truth(
    mut worker: crate::admin::route::executor::Worker,
    store: &str,
    name: &str,
    record: &StoreRecord,
    staged_copy: Option<&str>,
) -> Result<Truth> {
    worker.ready()?;
    let frame = SettleFrame {
        store: layerfs_home::names::StoreName::parse(store)?,
        name: name.to_owned(),
        store_record: Some(record.to_record().clone()),
        staged: staged_copy.map(str::to_owned),
    };
    let reply = worker.call("project.settle", frame.encode(), &mut |_| {})?;
    let staged_discarded = sdk_bool(reply.get("staged_discarded"));
    match reply.get_text("state") {
        Some("held") => Ok(Truth::Held),
        Some("absent") => Ok(Truth::Absent { staged_discarded }),
        Some("ready") => Ok(Truth::Ready(ProjectTruth {
            stack: reply.get("stack").cloned().unwrap_or_default(),
            commit: reply.get("commit").cloned().unwrap_or_default(),
            root: reply.get("root").cloned().unwrap_or_default(),
            created: reply.get("created").and_then(sdk_int),
            mutated: sdk_bool(reply.get("mutated")),
            manifest: reply
                .get("manifest")
                .filter(|v| !matches!(v, SdkValue::Null))
                .cloned(),
            installed: reply
                .get("installed")
                .filter(|v| !matches!(v, SdkValue::Null))
                .cloned(),
            staged_discarded,
        })),
        other => Err(refused(
            "Failed",
            format!("unexpected `project.settle` reply state {other:?}"),
        )),
    }
}

fn resolve_truth(
    home: &Path,
    store: &str,
    name: &str,
    record: &StoreRecord,
    existing: Option<&ProjectRecord>,
    prior_op: Option<&Op>,
) -> Result<Truth> {
    let _lease = lease::claim(home, store)?;
    match record.store_ref()? {
        StoreRef::Postgres { .. } => postgres_truth(home, store, name, record),
        reference @ StoreRef::Sqlite { machine, .. } => match executor::plan(home, reference)? {
            Executor::Local => local_sqlite_truth(home, store, name, record, existing),
            Executor::Worker(worker) => {
                let staged = prior_op.and_then(|op| {
                    (op.args().get_text("machine") == Some(machine.as_str()))
                        .then(|| op.args().get_text("copy"))
                        .flatten()
                });
                worker_truth(worker, store, name, record, staged)
            }
        },
    }
}

/// Queries (and forward-forks `main` if needed) Store truth for `project.init`'s
/// same-folder convergence check, updating the local record if Store has it.
pub(crate) fn ensure_ready_for_init(
    home: &Path,
    store: &str,
    name: &str,
    record: &StoreRecord,
    existing: &ProjectRecord,
) -> Result<Option<ProjectTruth>> {
    match resolve_truth(home, store, name, record, Some(existing), None)? {
        Truth::Absent { .. } | Truth::Held => Ok(None),
        Truth::Ready(truth) => Ok(Some(truth)),
    }
}

/// Settles project `store`/`name` when its record holds a dead
/// `project.init` `op` (through the settle core: decided once from the
/// Store's truth outside the home's lock, written once under it if the
/// record did not change meanwhile, else `Conflict`), or is an incomplete
/// SQLite record with no `op` ([`complete_unowned`]). A copy the Init
/// still reads on a worker is `Busy`, the `op` kept (S3).
pub fn settle_project(home: &Path, store: &str, name: &str) -> Result<SettleOutcome> {
    if !paths::store_record(home, store).is_file() {
        return Ok(SettleOutcome::Unchanged);
    }
    let Some(store_record) = StoreRecord::read(home, store)? else {
        return Ok(SettleOutcome::Unchanged);
    };
    let existing = match ProjectRecord::read(home, store, name) {
        Ok(Some(rec)) => rec,
        Ok(None) | Err(_) => return Ok(SettleOutcome::Unchanged),
    };
    if !needs_settle(&store_record, &existing)? {
        return Ok(SettleOutcome::Unchanged);
    }
    store_record.unblocked()?;
    store_record.admit_machine(home)?;
    if existing.op().is_none() {
        return complete_unowned(home, &store_record, name, &existing);
    }
    let entity = Project {
        home,
        store: &store_record,
        name,
        done: Cell::new(None),
    };
    core::settle(&entity, Reach::Calls, None)?;
    Ok(entity.done.take().unwrap_or(SettleOutcome::Unchanged))
}

/// A SQLite entry with a stack, no `op` and an incomplete record (its last
/// write was lost): completed from the Store's list. It names no operation
/// for the settle core to settle, so it keeps this small path: the same
/// decide-once and write-once-if-unchanged rule.
fn complete_unowned(
    home: &Path,
    store: &StoreRecord,
    name: &str,
    existing: &ProjectRecord,
) -> Result<SettleOutcome> {
    let Truth::Ready(truth) = resolve_truth(home, store.name(), name, store, Some(existing), None)?
    else {
        return Ok(SettleOutcome::Unchanged);
    };
    let _lock = home_lock::take(home)?;
    let Some(current) = ProjectRecord::read(home, store.name(), name)? else {
        return Ok(SettleOutcome::Unchanged);
    };
    if current.to_record() != existing.to_record() {
        return Err(refused(
            "Conflict",
            format!(
                "project {}/{name} changed while it was being completed; nothing was written",
                store.name()
            ),
        ));
    }
    let forked_main = truth.mutated;
    completed(current, name, truth, None).write(home)?;
    Ok(SettleOutcome::Settled { forked_main })
}

/// Settles every recorded project in Store `store` (used by maintenance operations).
pub fn settle_store_projects(home: &Path, store: &str) -> Result<()> {
    let dir = paths::store_dir(home, store).join("project");
    let entries = paths::names(&dir).map_err(failed)?;
    for name in entries {
        settle_project(home, store, &name)?;
    }
    Ok(())
}

/// Runs worker-side `project.settle` under `root`: checks active stacks, forward-forks
/// `"main"` if missing, writes complete worker discovery record, and discards any unheld
/// staging copy named by `staged`.
pub fn settle_in_worker(root: &Path, args: &SdkValue) -> Outcome {
    let frame = SettleFrame::decode(args)?;
    let store = frame.store.as_str();
    // a copy its Init still reads is held by that Init, which still runs
    // here: nothing is read or settled, and the host keeps the `op` (S3)
    let (staged_discarded, held) = discard_staged(root, &frame);
    if held {
        return Ok(SdkValue::map([("state", SdkValue::text("held"))]));
    }
    let store_file = paths::store_file(root, store);
    // Missing Store file proves nothing about project existence; fail like `open_direct` so pending `init` op stays.
    if !store_file.is_file() {
        return Err(refused(
            "NoStore",
            format!("no installed Store at {}", store_file.display()),
        ));
    }
    let open = OpenArgs::in_root(root, store, frame.store_record.clone());
    let id = match &frame.store_record {
        Some(raw) => identity_in(&StoreRecord::from_record(store, raw.clone()))?,
        None => {
            return Err(refused(
                "InvalidInput",
                "project.settle requires `store_record`",
            ))
        }
    };
    let (mut found, mut sqlite_version) = projects_in_diagnostic(&store_file, &id)?;
    let Some(item) = found.iter().find(|f| f.name == frame.name) else {
        return Ok(SdkValue::map([
            ("state", SdkValue::text("absent")),
            ("staged_discarded", SdkValue::Bool(staged_discarded)),
        ]));
    };
    let mut mutated = false;
    let mut commit_root: Option<(SdkValue, SdkValue)> = None;
    if item.main.is_none() {
        let Some((stack, forked)) = with_service(&open, |service| {
            ensure_main_branch(&service.store, &frame.name)
        })?
        else {
            return Ok(SdkValue::map([
                ("state", SdkValue::text("absent")),
                ("staged_discarded", SdkValue::Bool(staged_discarded)),
            ]));
        };
        mutated = forked;
        let snap = with_service(&open, |service| {
            snapshot_for_name(&service.store, stack.name.as_str())
        })?;
        commit_root = Some(commit_and_root(&snap));
        (found, sqlite_version) = projects_in_diagnostic(&store_file, &id)?;
    }
    let Some(item) = found.into_iter().find(|f| f.name == frame.name) else {
        return Ok(SdkValue::map([
            ("state", SdkValue::text("absent")),
            ("staged_discarded", SdkValue::Bool(staged_discarded)),
        ]));
    };
    let (commit, root_val) = match commit_root {
        Some(pair) => pair,
        None => with_service(&open, |service| {
            let stacks = service
                .store
                .published(layerfs_project::store::projects)
                .map_err(lookup::published)?;
            let Some(stack) = stacks.into_iter().find(|s| s.name.as_str() == frame.name) else {
                return Err(refused(
                    "NoSuchProject",
                    format!("no project {store}/{}", frame.name),
                ));
            };
            let snap = snapshot_for_name(&service.store, stack.name.as_str())?;
            Ok(commit_and_root(&snap))
        })?,
    };
    let restored = Restored {
        identity: id,
        file: store_file,
        sqlite: sqlite_version,
    };
    let rebuilt = sqlite_rebuilt_from_found(store, &restored, &item, None)?;
    if let Some(rec) = &rebuilt {
        let entry = paths::project_dir(root, store, &frame.name);
        disk::private_dir(&entry)?;
        let _guard = discovery::guard(&entry)?;
        rec.write(root)?;
    }
    let mut fields = vec![
        ("state".to_owned(), SdkValue::text("ready")),
        ("mutated".to_owned(), SdkValue::Bool(mutated)),
        (
            "staged_discarded".to_owned(),
            SdkValue::Bool(staged_discarded),
        ),
        ("stack".to_owned(), item.stack),
        ("commit".to_owned(), commit),
        ("root".to_owned(), root_val),
    ];
    if let Some(rec) = rebuilt {
        if let Some(manifest) = rec.field("manifest").cloned() {
            fields.push(("manifest".to_owned(), manifest));
        }
        if let Some(installed) = rec.field("installed").cloned() {
            fields.push(("installed".to_owned(), installed));
        }
    }
    Ok(SdkValue::Map(fields))
}

/// Discards the Init's copy `frame.staged` on this worker, answering
/// `(discarded, held)`: a copy its Init still reads is held and left. A
/// discard that failed is neither, and the host records the copy.
fn discard_staged(root: &Path, frame: &SettleFrame) -> (bool, bool) {
    let Some(copy) = frame.staged.as_deref() else {
        return (false, false);
    };
    let discard = StageFrame {
        store: frame.store.as_str().to_owned(),
        name: frame.name.clone(),
        id: copy.to_owned(),
        step: StageStep::Discard,
    };
    match staged::run(root, &discard) {
        Ok(reply) => {
            let held = sdk_bool(reply.get("held")) && !sdk_bool(reply.get("discarded"));
            (!held, held)
        }
        Err(_) => (false, false),
    }
}
