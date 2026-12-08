//! The `project` family (#533 step 9): projects are `<store>/<project>`
//! everywhere. Init adds a folder as a new project to an existing Store, a
//! live add through the Store's writer (it does not seal), where the
//! Store's calls run: in the caller's process for a sqlite Store on
//! `native` or a PostgreSQL Store, in the machine's worker for a sqlite
//! Store on any other machine (#536 H11). The folder is always on the
//! caller's host: for a worker this process copies it to the machine
//! first (H11a). Records in the home list projects.
use crate::admin::open::lease;
use crate::admin::record::store::{StoreRecord, StoreRef};
use crate::admin::route::executor::{self, Executor};
use crate::admin::route::resolve;
use crate::admin::stage::stage;
use crate::backend::sqlite::family::progress;
use crate::data::project::frame::{InitFrame, StageFrame, StageStep};
use crate::data::project::init::postgresql::PgProjectAdd;
use crate::data::project::init::sqlite::{add_project_stoppable, ProjectAdd};
use crate::data::project::record::project::ProjectRecord;
use crate::data::project::{record::intent, status::live};
use layerfs_home::names::{ProjectRef, StoreName};
use layerfs_home::record::intent::FIELD;
use layerfs_home::reply::events::{Events, PhaseUpdate};
use layerfs_home::reply::outcome::{refused, stopped, Outcome};
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

/// Default Init time limit: one hour.
const INIT_TIMEOUT_MS: i64 = 3_600_000;

/// `project.init(project, folder, { timeout })`.
#[derive(Clone, Debug)]
pub struct ProjectInit {
    /// The new project.
    pub project: ProjectRef,
    /// The folder on this host.
    pub folder: String,
    /// The time limit in milliseconds, [`INIT_TIMEOUT_MS`] when absent.
    pub timeout: Option<i64>,
}

/// The project.listed check `project doctor` makes: project `project`'s
/// record against its Store's own filtered list, read where the Store's
/// calls run. A project its Store no longer lists (retired, or absent) is
/// `NoSuchProject` even when its home entry remains (spec §4.2); a Store
/// that cannot be listed is its refusal. Answers the project's record
/// fields ([`ProjectRecord::answer`]).
pub fn get(home: &Path, project: &ProjectRef) -> Outcome {
    let target = resolve::target(home, &project.to_string())?;
    let live = live::projects(home, &target.store, &target.record, false).map_err(|refusal| {
        crate::data::unknown::named_unknown(refusal, "store", &target.store, None)
    })?;
    let record = ProjectRecord::read(home, &target.store, &target.project)?
        .ok_or_else(|| refused("NoSuchProject", format!("no project {project}")))?;
    if live::find(&record, &target.project, &live).is_none() {
        return Err(refused("NoSuchProject", format!("no project {project}")));
    }
    Ok(layerfs_home::reply::values::map_of(
        record.answer(&target.record),
    ))
}

fn same_folder(recorded: &str, requested: &str) -> bool {
    if Path::new(recorded) == Path::new(requested) {
        return true;
    }
    match (
        std::fs::canonicalize(recorded),
        std::fs::canonicalize(requested),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// `project.init`'s answer: the project's record fields, `commit` (main's
/// first Layer, the full id), `unchanged`, `root` and `outcome`.
fn init_answer(
    home: &Path,
    store: &StoreName,
    name: &str,
    record: &StoreRecord,
    commit: SdkValue,
    root: SdkValue,
    unchanged: bool,
) -> Outcome {
    let project = ProjectRecord::read(home, store.as_str(), name)?
        .unwrap_or_else(|| ProjectRecord::from_record(store.as_str(), name, SdkValue::Null));
    let outcome = if unchanged { "unchanged" } else { "created" };
    let mut fields: Vec<(String, SdkValue)> = vec![
        ("commit".to_owned(), commit),
        ("unchanged".to_owned(), SdkValue::Bool(unchanged)),
        ("outcome".to_owned(), SdkValue::text(outcome)),
    ];
    fields.extend(
        project
            .answer(record)
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v)),
    );
    fields.push(("root".to_owned(), root));
    Ok(SdkValue::Map(fields))
}

fn created(
    home: &Path,
    store: &StoreName,
    name: &str,
    record: &StoreRecord,
    added: &SdkValue,
) -> Outcome {
    init_answer(
        home,
        store,
        name,
        record,
        added.get("layer").cloned().unwrap_or_default(),
        added.get("root").cloned().unwrap_or_default(),
        false,
    )
}

/// The add of `folder` as project `name` of Store `store` in `home`.
fn project_add(
    home: &Path,
    store: &StoreName,
    name: &str,
    folder: &str,
    timeout: i64,
) -> ProjectAdd {
    ProjectAdd {
        home: home.to_path_buf(),
        store: store.clone(),
        name: name.to_owned(),
        source: folder.into(),
        timeout_ms: Some(timeout),
        store_record: None,
    }
}

/// `project.init(project, folder, { timeout, on_progress })`. Its progress
/// is a push's (#536 §10b), `{ phase, done, total }`: `check`, `send`
/// (bytes, to a worker only), `install` (Init adds the folder to the
/// Store) and `record` (the home's project record), whatever the route.
/// The project's entry is claimed with the Init's `op` before the first
/// effect and settled by the outcome ([`crate::data::project::record::intent`]): while it
/// runs the project is listed `busy`, and an Init whose outcome is not
/// known leaves it `broken` `unresolved`.
pub fn init(home: &Path, events: &mut Events<'_>, request: &ProjectInit) -> Outcome {
    if events.stopped() {
        let where_machine =
            crate::admin::record::store::sqlite_machine(home, request.project.store.as_str());
        return Err(stopped(Some("check"), false, where_machine.as_deref()));
    }
    let home = home.to_path_buf();
    let (store, name) = (&request.project.store, request.project.project.as_str());
    let folder = request.folder.as_str();
    if !Path::new(folder).is_absolute() {
        return Err(refused(
            "InvalidInput",
            "the folder must be an absolute path",
        ));
    }
    // a folder that is not there, or not a directory, is refused before the
    // entry is claimed, so it leaves nothing behind whatever the route; a
    // link is left to the route, as before
    let link = std::fs::symlink_metadata(folder).is_ok_and(|meta| meta.file_type().is_symlink());
    if !link {
        crate::data::project::init::send::root(Path::new(folder))?;
    }
    let record = StoreRecord::read(&home, store)?.ok_or_else(|| {
        refused(
            "NotFound",
            format!("no Store named {store}; `store create {store}` makes one"),
        )
    })?;
    record.unblocked()?;
    crate::data::project::record::settle::settle_project(&home, store.as_str(), name)?;
    if let Ok(Some(existing)) = ProjectRecord::read(&home, store.as_str(), name) {
        if existing.op().is_none()
            && existing
                .field("folder")
                .and_then(|v| match v {
                    SdkValue::Text(s) => Some(s.as_str()),
                    _ => None,
                })
                .is_some_and(|recorded| same_folder(recorded, folder))
        {
            record.admit_machine(&home)?;
            record.unheld()?;
            if let Some(truth) = crate::data::project::record::settle::ensure_ready_for_init(
                &home,
                store.as_str(),
                name,
                &record,
                &existing,
            )? {
                let mut updated = existing.clone();
                let mut needs_write = updated.field("stack").is_none();
                updated = updated.with("stack", truth.stack.clone());
                if updated.created().is_none() {
                    needs_write = true;
                    updated = match truth.created {
                        Some(ms) => updated.with("created", SdkValue::Int(ms)),
                        None => updated.created_now(),
                    };
                }
                if let Some(manifest) = &truth.manifest {
                    if updated.field("manifest").is_none() {
                        needs_write = true;
                        updated = updated.with("manifest", manifest.clone());
                    }
                }
                if let Some(installed) = &truth.installed {
                    if updated.field("installed").is_none() {
                        needs_write = true;
                        updated = updated.with("installed", installed.clone());
                    }
                }
                if needs_write {
                    let _lock = layerfs_home::lock::home::take(&home)?;
                    updated.write(&home)?;
                }
                return init_answer(&home, store, name, &record, truth.commit, truth.root, true);
            }
        }
    }
    progress(events, "check", None);
    let timeout = request.timeout.unwrap_or(INIT_TIMEOUT_MS);
    intent::claim_with(
        &home,
        store.as_str(),
        name,
        "check",
        SdkValue::map([("folder", SdkValue::text(folder))]),
    )?;
    // a local add keeps its entry for diagnosis on a failure it cannot
    // classify; a worker's or a PostgreSQL add says `Unknown` when it does
    // not know
    let local = matches!(record.store_ref()?, StoreRef::Sqlite { .. })
        && matches!(
            executor::plan(&home, record.store_ref()?),
            Ok(Executor::Local)
        );
    let outcome = route(&home, events, (store, name), folder, timeout, &record);
    intent::settle_init(&home, store.as_str(), name, outcome, local)
}

/// Init's add of `folder` as project `name` of Store `store`, where the
/// Store's calls run, into the entry the Init claimed.
fn route(
    home: &Path,
    events: &mut Events<'_>,
    (store, name): (&StoreName, &str),
    folder: &str,
    timeout: i64,
    record: &StoreRecord,
) -> Outcome {
    let home = home.to_path_buf();
    let store_ref = record.store_ref()?;
    if let StoreRef::Postgres { .. } = store_ref {
        return init_postgresql(&home, events, store, name, folder, timeout, record);
    }
    // Init runs where the Store's calls run (H11)
    if let Executor::Worker(worker) = executor::plan(&home, store_ref)? {
        let call = InitCall {
            store,
            name,
            machine: store_ref.machine()?,
            folder,
            timeout,
        };
        return init_on_worker(&home, events, worker, call);
    }
    let where_machine = record.sqlite_machine();
    let (_lease, record) = lease::claim(&home, store)?;
    let add = project_add(&home, store, name, folder, timeout);
    stage!("project.init", "AfterCheck", events.stopped());
    if events.stopped() {
        return Err(stopped(Some("check"), false, where_machine));
    }
    progress(events, "install", None);
    intent::phase(&home, store.as_str(), name, "install")?;
    stage!("project.init", "BeforeInstall", events.stopped());
    let stop = events.stop().share();
    let added = events.run_alive("install", || {
        add_project_stoppable(&add, Some(stop)).map_err(|r| {
            if r.code == "Stopped" {
                stopped(Some("install"), false, where_machine)
            } else {
                r
            }
        })
    })??;
    stage!("project.init", "AfterInstall", events.stopped());
    // the project's record keeps when it was made, and the Init's `op` ends
    progress(events, "record", None);
    {
        let _lock = layerfs_home::lock::home::take(&home)?;
        if let Some(project) = ProjectRecord::read(&home, store, name)? {
            project
                .created_now()
                .with("folder", SdkValue::text(folder))
                .without(FIELD)
                .write(&home)?;
        }
    }
    stage!("project.init", "AfterRecord", events.stopped());
    created(&home, store, name, &record, &added)
}

/// What one `project.init` into a worker's Store names.
struct InitCall<'a> {
    store: &'a StoreName,
    name: &'a str,
    machine: &'a str,
    folder: &'a str,
    timeout: i64,
}

/// Asks the worker to discard the copy an Init stopped before its install
/// sent; a copy the worker does not say it discarded is recorded as an
/// `init_staged` leftover for the next maintenance call. A record that
/// cannot be written is answered, for the stop to attach ([`stopped_with`]).
fn discard_sent(
    worker: &mut crate::admin::route::executor::Worker,
    copy: &crate::data::project::init::send::Copy<'_>,
) -> Result<(), layerfs_protocol::sdk::SdkRefusal> {
    let (home, store, name, machine) = (copy.home, copy.store, copy.name, copy.machine);
    let discard = StageFrame {
        store: store.to_owned(),
        name: name.to_owned(),
        id: copy.id.clone(),
        step: StageStep::Discard,
    }
    .encode();
    let discarded = worker
        .call("project.stage", discard, &mut |_| {})
        .is_ok_and(|reply| {
            !matches!(reply.get("held"), Some(SdkValue::Bool(true)))
                || matches!(reply.get("discarded"), Some(SdkValue::Bool(true)))
        });
    if !discarded {
        if let Some(op) = ProjectRecord::read(home, store, name)?.and_then(|r| r.op()) {
            intent::record_staged(home, (store, name), &op, machine, &copy.id)?;
        }
    }
    Ok(())
}

/// The answer of a worker Init stopped before its Init request was sent:
/// `Stopped { phase, committed: false, where: machine }`, with `ended`'s
/// failure beside it when the stop could not discard or record its copy
/// or remove its entry (the S4 shape [`intent::settle_init`] answers: the
/// message's `; settling its entry failed too: …` and `detail.settle`).
/// The failure never replaces the Init's own `Stopped` (layerfs-project#373
/// B7), and its entry stays for the call that settles it.
fn stopped_with(
    phase: &str,
    machine: &str,
    ended: Result<(), layerfs_protocol::sdk::SdkRefusal>,
) -> layerfs_protocol::sdk::SdkRefusal {
    let stop = stopped(Some(phase), false, Some(machine));
    crate::admin::record::intent::with_settle(stop, ended)
}

/// `project.init` into a sqlite Store on another machine (H11, H11a): this
/// process walks the folder on its own host (refusing what Init would
/// before the machine is reached), checks the machine has room for a copy,
/// copies it to the machine's worker ([`crate::data::project::init::send`]), and the
/// worker adds the copy under its own lease and removes the copy. This process holds the Store's lease meanwhile, as for
/// any call it sends there, then records the project in the home. One
/// attempt per request: a lost answer is `Unknown`, and the claimed entry
/// stays with its `op` uncertain (`project list` shows the project `broken`
/// `unresolved`; the Store may hold it). A stop before the Init request is
/// sent discards the copy ([`discard_sent`]) and answers `Stopped`
/// ([`stopped_with`]).
fn init_on_worker(
    home: &Path,
    events: &mut Events<'_>,
    mut worker: crate::admin::route::executor::Worker,
    call: InitCall<'_>,
) -> Outcome {
    use crate::data::project::init::send;
    let home = home.to_path_buf();
    let InitCall {
        store,
        name,
        machine,
        folder,
        timeout,
    } = call;
    let total = send::measure_stoppable(Path::new(folder), name, Some(events.stop_flag()))
        .map_err(|r| {
            if r.code == "Stopped" {
                stopped(Some("check"), false, Some(machine))
            } else {
                r
            }
        })?;
    let copy = send::Copy {
        home: &home,
        store,
        name,
        machine,
        folder: Path::new(folder),
        id: send::new_id()?,
        timeout_ms: timeout,
    };
    stage!("project.init", "AfterCheck", events.stopped());
    if events.stopped() {
        return Err(stopped(Some("check"), false, Some(machine)));
    }
    send::room(&mut worker, &copy, total)?;
    // the lease is taken under the Store's lock with the record read there
    let (lease, record) = lease::claim(&home, store)?;
    // the copy is named on the Init's `op`, so the call that settles an
    // Init whose owner is gone (`project delete`) removes it (spec v20)
    let left = SdkValue::map([
        ("folder", SdkValue::text(folder)),
        ("copy", SdkValue::text(&copy.id)),
        ("machine", SdkValue::text(machine)),
    ]);
    intent::phase_with(&home, store.as_str(), name, "send", left)?;
    let sent = send::send(events, &worker, &copy, total)?;
    stage!("project.init", "AfterSend", events.stopped());
    if events.stopped() {
        let ended = discard_sent(&mut worker, &copy);
        return Err(stopped_with("send", machine, ended));
    }
    let request = InitFrame {
        store: store.clone(),
        name: Some(name.to_owned()),
        staged: copy.id.clone(),
        timeout_ms: Some(timeout),
        store_record: Some(record.to_record().clone()),
        counts: Some(sent),
    }
    .encode();
    progress(events, "install", None);
    intent::phase(&home, store.as_str(), name, "install")?;
    stage!("project.init", "BeforeInstall", events.stopped());
    // the last stop point: a stop asked before the worker's Init is sent ends
    // the Init here, its copy discarded and its entry gone, as certain as a
    // stop after the send; once sent, the Init is never cancelled (S2, B11)
    if events.stopped() {
        drop(lease);
        // a copy neither discarded nor recorded keeps its entry
        let ended = discard_sent(&mut worker, &copy)
            .and_then(|()| intent::abandon(&home, store.as_str(), name));
        return Err(stopped_with("install", machine, ended));
    }
    let sent_ms = layerfs_home::disk::now_ms();
    let added = events.run_phased(Some("install"), |tx| {
        worker.call("project.init", request, &mut |event| {
            let _ = tx.send(PhaseUpdate::Event(event));
        })
    });
    drop(lease);
    let added = added?.map_err(|refusal| {
        // A lost answer is `Unknown`; name the project it may have
        // initialized (spec §10 A6), whether the transport lost the reply or
        // the worker reported a bare `UnknownOutcome` (F43R4-2).
        let mut refusal = crate::data::unknown::named_unknown(refusal, "project", name, None);
        if refusal.code == "Unknown" {
            let left = send::left(machine, &copy.id);
            refusal.message = format!(
                "{}; the worker removes its copy {left} when its Init ends",
                refusal.message
            );
            // the worker's Init removes its copy when it ends; while it runs
            // it holds the copy, so `project delete` leaves it alone
            let left = send::Left {
                store,
                project: name,
                machine,
                copy: &copy.id,
                phase: "install",
                sent_ms,
                timeout_ms: timeout,
            };
            send::log_left(&home, &left, &refusal.message);
        }
        refusal
    })?;
    stage!("project.init", "AfterInstall", events.stopped());
    let stack = added.get("stack").cloned().unwrap_or_default();
    // the worker's `manifest` and `installed` complete the record (#749);
    // a worker that sends none (an older build) or sends ones that are not
    // a complete Normal pair leaves it for a move or a Sandbox create
    // to complete from the Store file, the latter logged: the project is
    // already in the Store, so the Init does not fail over it
    let initialised =
        ProjectRecord::initialised(store, name, stack).with("folder", SdkValue::text(folder));
    let project = match (added.get("manifest"), added.get("installed")) {
        (None, None) => initialised,
        (manifest, installed) => {
            let full = (initialised.clone())
                .with("manifest", manifest.cloned().unwrap_or_default())
                .with("installed", installed.cloned().unwrap_or_default());
            if crate::data::project::record::restored::complete(&full) {
                full
            } else {
                let _ = layerfs_home::disk::log_line(
                    &home,
                    "repair.jsonl",
                    &SdkValue::map([
                        ("at", SdkValue::Int(layerfs_home::disk::now_ms())),
                        ("call", SdkValue::text("project.init")),
                        ("store", SdkValue::text(store.as_str())),
                        ("project", SdkValue::text(name)),
                        (
                            "message",
                            SdkValue::text(
                                "the worker's manifest and installed manifest are not a complete Normal pair; the record keeps neither",
                            ),
                        ),
                    ]),
                );
                initialised
            }
        }
    };
    progress(events, "record", None);
    {
        let _lock = layerfs_home::lock::home::take(&home)?;
        project.write(&home)?;
    }
    stage!("project.init", "AfterRecord", events.stopped());
    created(&home, store, name, &record, &added)
}

/// `project.init` into a PostgreSQL Store (#533 step 10b): the live add
/// runs in this process against the schema; the project's record names its
/// LayerStack, as `store.connect` writes it for the projects it finds.
fn init_postgresql(
    home: &Path,
    events: &mut Events<'_>,
    store: &StoreName,
    name: &str,
    folder: &str,
    timeout: i64,
    _record: &StoreRecord,
) -> Outcome {
    let home = home.to_path_buf();
    // this process uses the Store meanwhile, as a sqlite Init does
    let (_lease, record) = lease::claim(&home, store)?;
    let add = PgProjectAdd {
        add: ProjectAdd {
            store_record: Some(record.to_record().clone()),
            ..project_add(&home, store, name, folder, timeout)
        },
        postgresql: crate::backend::postgresql::connect::selection(&record)?,
    };
    if events.stopped() {
        return Err(stopped(Some("check"), false, None));
    }
    progress(events, "install", None);
    intent::phase(&home, store.as_str(), name, "install")?;
    let stop = events.stop().share();
    let added = events.run_alive("install", || {
        crate::data::project::init::postgresql::add_project_stoppable(&add, Some(stop)).map_err(
            |r| {
                if r.code == "Stopped" {
                    stopped(Some("install"), false, None)
                } else {
                    r
                }
            },
        )
    })??;
    let stack = added.get("stack").cloned().unwrap_or_default();
    progress(events, "record", None);
    {
        let _lock = layerfs_home::lock::home::take(&home)?;
        ProjectRecord::initialised(store, name, stack)
            .with("folder", SdkValue::text(folder))
            .write(&home)?;
    }
    created(&home, store, name, &record, &added)
}
