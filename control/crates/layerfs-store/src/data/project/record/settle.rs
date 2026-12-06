//! Forward settlement for `project.init` across Local SQLite, Worker SQLite, and PostgreSQL (#225 Step 7):
//! resolves half-initialized or interrupted projects strictly inside write and maintenance calls using
//! Store truth under short locks (R1/R2/R6), while leaving read calls (`get`/`list`) untouched (R4).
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
use layerfs_home::lock::home as home_lock;
use layerfs_home::record::intent::{Op, FIELD};
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use layerfs_store_service::lookup;
use layerfs_store_service::store::Store;
use std::path::Path;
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
    Absent { staged_discarded: bool },
    Ready(ProjectTruth),
}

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

fn adopt_dead_op(
    home: &Path,
    store: &StoreRecord,
    name: &str,
) -> Result<(bool, Option<Op>, Option<ProjectRecord>)> {
    let _lock = home_lock::take(home)?;
    let existing = match ProjectRecord::read(home, store.name(), name) {
        Ok(Some(rec)) => rec,
        Ok(None) | Err(_) => return Ok((false, None, None)),
    };
    if !needs_settle(store, &existing)? {
        return Ok((false, None, Some(existing)));
    }
    let prior_op = existing.op().filter(|op| op.name() == INIT);
    let updated = if let Some(prior) = &prior_op {
        let adopted = Op::begin(INIT, "settle", prior.args().clone())?.as_uncertain();
        let next = existing.clone().with(FIELD, adopted.to_record().clone());
        next.write(home)?;
        next
    } else {
        existing
    };
    Ok((true, prior_op, Some(updated)))
}

fn restore_prior_op(home: &Path, store: &str, name: &str, prior_op: Option<Op>) {
    let Some(prior) = prior_op else {
        return;
    };
    if let Ok(_lock) = home_lock::take(home) {
        if let Ok(Some(cur)) = ProjectRecord::read(home, store, name) {
            if cur
                .op()
                .is_some_and(|op| op.mine() && op.phase() == "settle")
            {
                let restored = cur.with(FIELD, intent::unowned(prior).to_record().clone());
                let _ = restored.write(home);
            }
        }
    }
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
        Truth::Absent { .. } => Ok(None),
        Truth::Ready(truth) => Ok(Some(truth)),
    }
}

/// Settles project `store`/`name` under short locks against Store truth when its
/// record holds a dead `project.init` `op` or an incomplete record.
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

    let (adopted, prior_op, adopted_rec) = adopt_dead_op(home, &store_record, name)?;
    if !adopted {
        return Ok(SettleOutcome::Unchanged);
    }
    let truth = resolve_truth(
        home,
        store,
        name,
        &store_record,
        adopted_rec.as_ref(),
        prior_op.as_ref(),
    );
    let truth = match truth {
        Ok(truth) => truth,
        Err(refusal) => {
            restore_prior_op(home, store, name, prior_op);
            return Err(refusal);
        }
    };

    let staged_copy = prior_op.as_ref().and_then(|op| {
        Some((
            op.id(),
            op.args().get_text("machine")?,
            op.args().get_text("copy")?,
        ))
    });
    match truth {
        Truth::Absent { staged_discarded } => {
            if let (false, Some((op_id, machine, copy))) = (staged_discarded, staged_copy) {
                let _ = record_init_staged(home, store, machine, op_id, disk::now_ms(), name, copy);
            }
            if prior_op.is_some() {
                intent::remove_entry(home, store, name)?;
                return Ok(SettleOutcome::RemovedEntry);
            }
            Ok(SettleOutcome::Unchanged)
        }
        Truth::Ready(truth) => {
            if let (false, Some((op_id, machine, copy))) = (truth.staged_discarded, staged_copy) {
                if discard_init_staged_copy(home, store, name, machine, copy).is_err() {
                    let _ =
                        record_init_staged(home, store, machine, op_id, disk::now_ms(), name, copy);
                }
            }
            let _lock = home_lock::take(home)?;
            let current = ProjectRecord::read(home, store, name)?.unwrap_or_else(|| {
                ProjectRecord::from_record(
                    store,
                    name,
                    SdkValue::map([("name", SdkValue::text(name))]),
                )
            });
            let folder = current.field("folder").cloned().or_else(|| {
                prior_op
                    .as_ref()
                    .and_then(|op| op.args().get("folder").cloned())
                    .filter(|v| !matches!(v, SdkValue::Null))
            });
            let mut updated = current
                .without(FIELD)
                .with("name", SdkValue::text(name))
                .with("stack", truth.stack.clone());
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
            updated.write(home)?;
            Ok(SettleOutcome::Settled {
                forked_main: truth.mutated,
            })
        }
    }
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
    let store_file = paths::store_file(root, store);
    // Missing Store file proves nothing about project existence; fail like `open_direct` so pending `init` op stays.
    if !store_file.is_file() {
        return Err(refused(
            "NoStore",
            format!("no installed Store at {}", store_file.display()),
        ));
    }
    let mut staged_discarded = false;
    let discard_if_any = |staged_discarded: &mut bool| {
        if let Some(copy) = frame.staged.as_deref() {
            let discard = StageFrame {
                store: store.to_owned(),
                name: frame.name.clone(),
                id: copy.to_owned(),
                step: StageStep::Discard,
            };
            if let Ok(reply) = staged::run(root, &discard) {
                if !sdk_bool(reply.get("held")) || sdk_bool(reply.get("discarded")) {
                    *staged_discarded = true;
                }
            }
        }
    };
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
        discard_if_any(&mut staged_discarded);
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
            discard_if_any(&mut staged_discarded);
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
        discard_if_any(&mut staged_discarded);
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
    discard_if_any(&mut staged_discarded);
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
