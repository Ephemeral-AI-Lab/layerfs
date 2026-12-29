//! Forward settlement for `project.init` across Local SQLite, Worker SQLite, and PostgreSQL (#225 Step 7):
//! resolves half-initialized or interrupted projects strictly inside write and maintenance calls using
//! Store truth (R1/R2/R6), while leaving read calls (`get`/`list`) untouched (R4). A dead Init `op`
//! is settled by the settle core (`layerfs_home::record::settle`): decided once from the Store's
//! truth with no lock held, written once under the home's lock only if the entry did not change.
use crate::admin::open::args::OpenArgs;
use crate::admin::open::lease;
use crate::admin::open::service::with_service;
use crate::admin::record::identity::identity_in;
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
    BranchId, BranchSnapshot, ForkRequest, ForkSource, HistoryError, HistoryName, LayerStackId,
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
        StoreKind::Sqlite => Ok(rec.stack_id().is_some() && !complete(rec)),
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
        let truth = resolve_truth(self.home, store, self.name, self.store, record, false)?;
        Ok(match truth {
            Truth::Held => Decision::Live(core::busy(
                "project",
                &self.label(),
                op,
                "its Init still reads its copy on the machine",
            )),
            Truth::Absent { .. } if record.stack_id().is_some() => {
                return Err(refused(
                    "Conflict",
                    "recorded Init Stack is no longer ready",
                ));
            }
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

/// Only a torn legacy Init can predate the atomic publication of main.
/// Pin the fork and its result to the same Stack even if the name changes.
fn main_snapshot(
    store: &Store,
    name: &str,
    expected: Option<LayerStackId>,
) -> Result<Option<(BranchSnapshot, bool)>> {
    let project = HistoryName::new(name).map_err(lookup::history)?;
    let main =
        HistoryName::new(layerfs_store_service::history::branch::MAIN).map_err(lookup::history)?;
    let snapshot = || {
        store
            .published(|h| h.branch_snapshot_named(&project, &main))
            .map_err(lookup::published)
    };
    match snapshot()? {
        NamedSnapshot::Found(snap) => {
            if expected.is_some_and(|id| id != snap.branch.stack) {
                return Ok(None);
            }
            return Ok(Some((*snap, false)));
        }
        NamedSnapshot::NoStack => return Ok(None),
        NamedSnapshot::NoBranch if expected.is_some() => return Ok(None),
        NamedSnapshot::NoBranch => {}
    }
    let Some(stack) = store
        .published(|h| h.layer_stack_named(&project))
        .map_err(lookup::published)?
    else {
        return Ok(None);
    };
    let forked = match store.history().fork(&ForkRequest {
        stack: stack.id,
        branch: BranchId::named(stack.id, &main),
        name: main.clone(),
        source: ForkSource::Layer(stack.head_layer),
    }) {
        Ok(_) => true,
        Err(HistoryError::NameTaken(_)) => false,
        Err(err) => return Err(lookup::history(err)),
    };
    match snapshot()? {
        NamedSnapshot::Found(snap) if snap.branch.stack == stack.id => Ok(Some((*snap, forked))),
        _ => Err(refused("Conflict", "project changed during Init repair")),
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

/// All routes read one named snapshot. Only SQLite recovery needs the
/// installed manifests. Never pair a snapshot with a different Stack.
fn store_truth(
    open: &OpenArgs,
    name: &str,
    expected: Option<LayerStackId>,
    rebuild: Option<(&Path, &StoreRecord)>,
) -> Result<Truth> {
    let Some((snap, mutated)) = with_service(open, |service| {
        main_snapshot(&service.store, name, expected)
    })?
    else {
        return Ok(Truth::Absent {
            staged_discarded: false,
        });
    };
    let stack = SdkValue::text(hex(snap.branch.stack.as_slice()));
    let (commit, root) = commit_and_root(&snap);
    let mut truth = ProjectTruth {
        stack,
        commit,
        root,
        created: None,
        mutated,
        manifest: None,
        installed: None,
        staged_discarded: false,
    };
    if let Some((home, record)) = rebuild {
        let store = record.name();
        let identity = identity_in(record)?;
        let file = paths::store_file(home, store);
        let (found, sqlite) = projects_in_diagnostic(&file, &identity)?;
        let item = found
            .iter()
            .find(|f| f.name == name && f.stack == truth.stack)
            .filter(|f| {
                f.main
                    .as_ref()
                    .is_some_and(|m| m.stack == snap.branch.stack)
            })
            .ok_or_else(|| refused("Conflict", "project changed during Init repair"))?;
        let restored = Restored {
            identity,
            file,
            sqlite,
        };
        let rebuilt = sqlite_rebuilt_from_found(store, &restored, item, None)?
            .ok_or_else(|| refused("Conflict", "missing main during Init repair"))?;
        truth.created = rebuilt.created().and_then(sdk_int);
        truth.manifest = rebuilt.field("manifest").cloned();
        truth.installed = rebuilt.field("installed").cloned();
    }
    Ok(Truth::Ready(truth))
}

fn worker_truth(
    mut worker: crate::admin::route::executor::Worker,
    store: &str,
    name: &str,
    record: &StoreRecord,
    staged_copy: Option<&str>,
    expected: Option<LayerStackId>,
    inspect: bool,
) -> Result<Truth> {
    worker.ready()?;
    let frame = SettleFrame {
        store: layerfs_home::names::StoreName::parse(store)?,
        name: name.to_owned(),
        store_record: Some(record.to_record().clone()),
        staged: staged_copy.map(str::to_owned),
        expected,
        inspect,
    };
    let reply = worker.call("project.settle", frame.encode(), &mut |_| {})?;
    let staged_discarded = sdk_bool(reply.get("staged_discarded"));
    match reply.get_text("state") {
        Some("held") => Ok(Truth::Held),
        Some("absent") => Ok(Truth::Absent { staged_discarded }),
        Some("ready")
            if expected.is_some_and(|stack| {
                reply.get_text("stack") != Some(hex(stack.as_slice()).as_str())
            }) =>
        {
            Err(refused("Conflict", "worker returned a different Stack"))
        }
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
    existing: &ProjectRecord,
    inspect: bool,
) -> Result<Truth> {
    let expected = existing.stack_id();
    if expected.is_none() && (inspect || existing.op().is_none()) {
        return Ok(Truth::Absent {
            staged_discarded: false,
        });
    }
    let _lease = lease::claim(home, store)?;
    let reference = record.store_ref()?;
    if let StoreRef::Sqlite { machine, .. } = reference {
        if let Executor::Worker(worker) = executor::plan(home, reference)? {
            let prior = existing.op();
            let staged = prior.as_ref().and_then(|op| {
                (op.args().get_text("machine") == Some(machine.as_str()))
                    .then(|| op.args().get_text("copy"))
                    .flatten()
            });
            return worker_truth(worker, store, name, record, staged, expected, inspect);
        }
    }
    let open = OpenArgs::of_record(home, store, record)?;
    let sqlite = matches!(reference, StoreRef::Sqlite { .. });
    if sqlite && !paths::store_file(home, store).is_file() {
        return Err(refused("NoStore", format!("no installed Store {store}")));
    }
    let rebuild = !inspect && sqlite;
    store_truth(&open, name, expected, rebuild.then_some((home, record)))
}

/// Same-folder Init only observes a matching Stack with a published main.
pub(crate) fn ensure_ready_for_init(
    home: &Path,
    store: &str,
    name: &str,
    record: &StoreRecord,
    existing: &ProjectRecord,
) -> Result<Option<ProjectTruth>> {
    match resolve_truth(home, store, name, record, existing, true)? {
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
    let Truth::Ready(truth) = resolve_truth(home, store.name(), name, store, existing, false)?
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
    let _lease = crate::admin::open::lease::hold_worker(root, store)?;
    let open = OpenArgs::in_root(root, store, frame.store_record.clone());
    let raw = frame
        .store_record
        .ok_or_else(|| refused("InvalidInput", "project.settle requires `store_record`"))?;
    let record = StoreRecord::from_record(store, raw);
    if frame.inspect && frame.expected.is_none() {
        return Err(refused("InvalidInput", "inspection requires a Stack"));
    }
    let rebuild = (!frame.inspect).then_some((root, &record));
    let Truth::Ready(truth) = store_truth(&open, &frame.name, frame.expected, rebuild)? else {
        return Ok(SdkValue::map([
            ("state", SdkValue::text("absent")),
            ("staged_discarded", SdkValue::Bool(staged_discarded)),
        ]));
    };
    if !frame.inspect {
        let entry = paths::project_dir(root, store, &frame.name);
        disk::private_dir(&entry)?;
        let _guard = discovery::guard(&entry)?;
        let existing = ProjectRecord::read(root, store, &frame.name)?;
        if let Some(stack) = existing.as_ref().and_then(ProjectRecord::stack_id) {
            if truth.stack != SdkValue::text(hex(stack.as_slice())) {
                return Err(refused("Conflict", "worker project changed during repair"));
            }
        }
        let found = ProjectRecord::found(store, &frame.name, truth.stack.clone());
        completed(found, &frame.name, truth.clone(), None).write(root)?;
    }
    let mut fields = vec![
        ("state".to_owned(), SdkValue::text("ready")),
        ("mutated".to_owned(), SdkValue::Bool(truth.mutated)),
        (
            "staged_discarded".to_owned(),
            SdkValue::Bool(staged_discarded),
        ),
        ("stack".to_owned(), truth.stack),
        ("commit".to_owned(), truth.commit),
        ("root".to_owned(), truth.root),
    ];
    if let Some(manifest) = truth.manifest {
        fields.push(("manifest".to_owned(), manifest));
    }
    if let Some(installed) = truth.installed {
        fields.push(("installed".to_owned(), installed));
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
